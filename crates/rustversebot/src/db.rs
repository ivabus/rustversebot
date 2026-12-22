use anyhow::{Context, bail};
use libsql::{Builder, Connection, Database, params};
use serde::Serialize;
use std::collections::HashMap;
use uuid::Uuid;

mod admin;
pub(crate) use admin::AiFeature;

mod migrations;
#[cfg(test)]
use migrations::SCHEMA_VERSION;

#[cfg_attr(test, derive(Default))]
pub struct DeliveredTurn<'a> {
    pub session_id: Uuid,
    pub question: &'a str,
    pub image_ids: &'a [String],
    pub answer: &'a str,
    pub author: Option<i64>,
    pub references: rustverse_ai::TurnReferences,
}

pub struct PromptSession {
    pub id: Uuid,
    pub last_answer: Option<i32>,
    pub turns: Vec<rustverse_ai::ImagePromptTurn<String>>,
}

impl Default for PromptSession {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            last_answer: None,
            turns: Vec::new(),
        }
    }
}

#[derive(Serialize)]
pub struct AgentUser {
    id: i64,
    username: Option<String>,
    name: String,
    last_seen: String,
    command: String,
    decision: String,
    requests: i64,
    banned: bool,
}

/// A compact, normalized copy of a production season from Nanoka's index.
/// Details and rendered cards deliberately remain outside the cache.
#[derive(Debug, Clone)]
pub struct SeasonEvent {
    pub endgame_type: String,
    pub season_id: String,
    pub starts_at: String,
    pub ends_at: Option<String>,
    pub name: String,
}

/// Async persistence backed by a local libSQL database.
pub struct Db {
    // libSQL clones share transaction state. Hold the lock through commit/rollback
    // and through the last row of each query, including statements with RETURNING.
    connection: tokio::sync::Mutex<Connection>,
}

impl Db {
    /// Open a local `file:path.db` database.
    #[tracing::instrument(target = "rustverse::bot", name = "db.connect", skip_all, err)]
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let path = url
            .strip_prefix("file:")
            .context("TURSO_DATABASE_URL must use a local file: URL")?;
        if path.is_empty() {
            bail!("local database URL must include a path after file:");
        }
        let created_new = path != ":memory:" && !std::path::Path::new(path).exists();
        let database = Builder::new_local(path)
            .build()
            .await
            .with_context(|| format!("opening local libSQL database {path}"))?;
        #[cfg(unix)]
        if created_new {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let db = Self::from_database(database).await?;
        if path != ":memory:" {
            db.connection
                .lock()
                .await
                .execute_batch(
                    "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA secure_delete = ON;",
                )
                .await
                .context("configuring WAL mode")?;
        }
        Ok(db)
    }

    #[cfg(test)]
    pub async fn new_test() -> anyhow::Result<Self> {
        Self::from_database(Builder::new_local(":memory:").build().await?).await
    }

    async fn from_database(database: Database) -> anyhow::Result<Self> {
        let connection = database.connect().context("opening libSQL connection")?;
        connection
            .execute_batch("PRAGMA busy_timeout = 5000;")
            .await
            .context("setting libSQL busy timeout")?;
        let db = Self {
            connection: tokio::sync::Mutex::new(connection),
        };
        db.migrate().await?;
        Ok(db)
    }

    async fn optional_string(
        &self,
        sql: &str,
        args: impl libsql::params::IntoParams,
    ) -> anyhow::Result<Option<String>> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query(sql, args).await?;
        rows.next()
            .await?
            .map(|row| row.get(0))
            .transpose()
            .map_err(Into::into)
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.get_cookie", skip_all, err)]
    pub async fn get_cookie(&self) -> anyhow::Result<Option<String>> {
        self.optional_string(
            "SELECT cookie_string FROM cookies ORDER BY id DESC LIMIT 1",
            (),
        )
        .await
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.model_override", skip_all, err)]
    pub async fn model_override(&self) -> anyhow::Result<Option<String>> {
        self.optional_string("SELECT setting FROM ai_model WHERE id=1", ())
            .await
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.set_ai_model", skip_all, err)]
    pub async fn set_ai_model(&self, setting: &str) -> anyhow::Result<()> {
        let setting = if setting == "auto" {
            setting.to_owned()
        } else {
            setting.parse::<rustverse_ai::ModelSelection>()?.to_string()
        };
        self.connection
            .lock()
            .await
            .execute(
                "INSERT INTO ai_model(id,setting) VALUES(1,?1)
            ON CONFLICT(id) DO UPDATE SET setting=excluded.setting",
                [setting],
            )
            .await?;
        Ok(())
    }

    /// Follow only the selected answer's live ancestors, in conversational order.
    #[tracing::instrument(target = "rustverse::bot", name = "db.prompt_session", skip_all, err)]
    pub async fn prompt_session(
        &self,
        chat: i64,
        topic: Option<i32>,
        reply_to: i32,
        participant: Option<i64>,
    ) -> anyhow::Result<Option<PromptSession>> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query(
            "WITH RECURSIVE history(message_id,parent_id,question,answer,author,lookup_refs,image_ids,session_id,depth) AS (
                SELECT message_id,parent_id,question,answer,author,lookup_refs,image_ids,session_id,0 FROM prompt_turns
                WHERE chat_id=?1 AND topic_id IS ?2 AND expires_at>unixepoch()
                  AND message_id=COALESCE((SELECT first_id FROM prompt_parts WHERE chat_id=?1 AND message_id=?3),?3)
                UNION ALL
                SELECT p.message_id,p.parent_id,p.question,p.answer,p.author,p.lookup_refs,p.image_ids,p.session_id,h.depth+1
                FROM history h JOIN prompt_turns p ON p.chat_id=?1 AND p.message_id=h.parent_id
                WHERE p.topic_id IS ?2 AND p.expires_at>unixepoch()
             ) SELECT message_id,question,answer,author,lookup_refs,image_ids,session_id FROM history ORDER BY depth DESC",
            params![chat,topic,reply_to]).await?;
        let mut session = None;
        while let Some(row) = rows.next().await? {
            let session = match &mut session {
                Some(session) => session,
                None => session.insert(PromptSession {
                    id: row.get::<String>(6)?.parse()?,
                    last_answer: None,
                    turns: Vec::new(),
                }),
            };
            session.last_answer = Some(row.get(0)?);
            let mut question: String = row.get(1)?;
            if let Some(author) = row.get::<Option<i64>>(3)? {
                let speaker = if Some(author) == participant {
                    "Текущий участник"
                } else {
                    "Другой участник"
                };
                question = format!("[{speaker}] {question}");
            }
            let mut answer: String = row.get(2)?;
            if let Some(refs) = row.get::<Option<String>>(4)? {
                answer.push_str(&format!("\n\nПроверенные источники этой реплики: {refs}"));
            }
            session.turns.push(rustverse_ai::ImagePromptTurn {
                question,
                answer,
                images: serde_json::from_str(&row.get::<String>(5)?)?,
            });
        }
        Ok(session)
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.save_prompt_turn", skip_all, err)]
    pub async fn save_prompt_turn(
        &self,
        chat: i64,
        topic: Option<i32>,
        message: i32,
        parent: Option<i32>,
        turn: &DeliveredTurn<'_>,
    ) -> anyhow::Result<()> {
        let refs = (!turn.references.is_empty())
            .then(|| serde_json::to_string(&turn.references))
            .transpose()?;
        self.connection.lock().await
            .execute(
                "INSERT INTO prompt_turns(chat_id,topic_id,message_id,parent_id,question,answer,author,lookup_refs,image_ids,session_id)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(chat_id,message_id) DO NOTHING",
                params![chat, topic, message, parent, turn.question, turn.answer, turn.author, refs, serde_json::to_string(turn.image_ids)?, turn.session_id.to_string()],
            )
            .await?;
        Ok(())
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.save_prompt_part", skip_all, err)]
    pub async fn save_prompt_part(
        &self,
        chat: i64,
        first: i32,
        message: i32,
    ) -> anyhow::Result<()> {
        self.connection
            .lock()
            .await
            .execute(
                "INSERT INTO prompt_parts(chat_id,message_id,first_id)
             SELECT chat_id,?3,message_id FROM prompt_turns WHERE chat_id=?1 AND message_id=?2
             ON CONFLICT(chat_id,message_id) DO NOTHING",
                params![chat, first, message],
            )
            .await?;
        Ok(())
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.expire_prompt_sessions",
        skip_all,
        err
    )]
    pub async fn expire_prompt_sessions(&self) -> anyhow::Result<()> {
        self.connection
            .lock()
            .await
            .execute("DELETE FROM prompt_turns WHERE expires_at<=unixepoch()", ())
            .await?;
        Ok(())
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.admit_ai", skip_all, err)]
    pub async fn admit_ai(
        &self,
        user: i64,
        username: Option<&str>,
        name: &str,
        command: &str,
        admin: i64,
        capacity: bool,
    ) -> anyhow::Result<String> {
        // The decision, audit row, and cooldown trigger are one SQLite statement.
        self.optional_string("INSERT INTO ai_requests(user_id,username,full_name,command,decision)
            SELECT ?1,?2,?3,?4,CASE
              WHEN ?1=?5 THEN CASE WHEN ?6 THEN 'admin' ELSE 'busy' END
              WHEN EXISTS(SELECT 1 FROM ai_bans WHERE user_id=?1) THEN 'banned'
              WHEN EXISTS(SELECT 1 FROM ai_cooldowns WHERE user_id=?1 AND until_unix>unixepoch()) THEN 'limited'
              WHEN NOT ?6 THEN 'busy'
              ELSE 'allowed' END RETURNING decision",params![user,username,name,command,admin,capacity])
            .await?.context("missing AI access decision")
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.ban_ai", skip_all, err)]
    pub async fn ban_ai(&self, user: i64, banned: bool) -> anyhow::Result<()> {
        let sql = if banned {
            "INSERT OR IGNORE INTO ai_bans VALUES(?1)"
        } else {
            "DELETE FROM ai_bans WHERE user_id=?1"
        };
        self.connection.lock().await.execute(sql, [user]).await?;
        Ok(())
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.ai_users", skip_all, err)]
    pub async fn ai_users(&self, page: u32) -> anyhow::Result<Vec<AgentUser>> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query(
          "SELECT r.user_id,substr(r.username,1,32),substr(replace(replace(r.full_name,char(10),' '),char(13),' '),1,64),datetime(r.at_unix,'unixepoch','+3 hours'),
                  r.command,r.decision,g.n,b.user_id IS NOT NULL
           FROM (SELECT max(id) AS last_id,count(*) AS n FROM ai_requests GROUP BY user_id) g
           JOIN ai_requests r ON r.id=g.last_id LEFT JOIN ai_bans b ON b.user_id=r.user_id
           ORDER BY r.id DESC LIMIT 15 OFFSET ?1",[i64::from(page.saturating_sub(1))*15]).await?;
        let mut users = Vec::new();
        while let Some(r) = rows.next().await? {
            users.push(AgentUser {
                id: r.get(0)?,
                username: r.get(1)?,
                name: r.get(2)?,
                last_seen: r.get(3)?,
                command: r.get(4)?,
                decision: r.get(5)?,
                requests: r.get(6)?,
                banned: r.get::<i64>(7)? != 0,
            });
        }
        Ok(users)
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.reset_ai_limit", skip_all, err)]
    pub async fn reset_ai_limit(&self, user: i64) -> anyhow::Result<()> {
        self.connection
            .lock()
            .await
            .execute("DELETE FROM ai_cooldowns WHERE user_id=?1", [user])
            .await?;
        Ok(())
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.revision_cursors", skip_all, err)]
    pub async fn revision_cursors(
        &self,
        branch: &str,
        latest: &str,
    ) -> anyhow::Result<Vec<(i64, String)>> {
        let conn = self.connection.lock().await;
        conn.execute(
            "INSERT OR IGNORE INTO revision_cursors SELECT DISTINCT chat_id, ?1, ?2
             FROM users JOIN chat_features USING(chat_id) WHERE diff=1",
            [branch, latest],
        )
        .await?;
        let mut rows = conn
            .query(
                "SELECT chat_id, revision FROM revision_cursors JOIN chat_features USING(chat_id)
                 WHERE diff=1 AND branch=?1 AND revision != ?2 ORDER BY chat_id",
                [branch, latest],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push((r.get(0)?, r.get(1)?));
        }
        Ok(out)
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.revision_pending", skip_all, err)]
    pub(crate) async fn revision_pending(
        &self,
        chat: i64,
        branch: &str,
        previous: &str,
    ) -> anyhow::Result<bool> {
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT 1 FROM revision_cursors JOIN chat_features USING(chat_id)
             WHERE chat_id=?1 AND branch=?2 AND revision=?3 AND diff=1",
                params![chat, branch, previous],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.advance_revision", skip_all, err)]
    pub async fn advance_revision(
        &self,
        chat: i64,
        branch: &str,
        prev: &str,
        cur: &str,
    ) -> anyhow::Result<()> {
        self.connection.lock().await
            .execute(
                "UPDATE revision_cursors SET revision=?4 WHERE chat_id=?1 AND branch=?2 AND revision=?3",
                params![chat, branch, prev, cur],
            )
            .await?;
        Ok(())
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.delivered_beta_agents",
        skip_all,
        err
    )]
    pub async fn delivered_beta_agents(
        &self,
        chat: i64,
        cur: &str,
    ) -> anyhow::Result<std::collections::HashSet<u64>> {
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT agent FROM beta_deliveries WHERE chat_id=?1 AND revision=?2",
                params![chat, cur],
            )
            .await?;
        let mut agents = std::collections::HashSet::new();
        while let Some(row) = rows.next().await? {
            agents.insert(u64::try_from(row.get::<i64>(0)?)?);
        }
        Ok(agents)
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.pending_beta_parts",
        skip_all,
        err
    )]
    pub async fn pending_beta_parts(
        &self,
        chat: i64,
        cur: &str,
    ) -> anyhow::Result<std::collections::HashMap<u64, Vec<String>>> {
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT agent, remaining FROM beta_pending_text WHERE chat_id=?1 AND revision=?2",
                params![chat, cur],
            )
            .await?;
        let mut tails = std::collections::HashMap::new();
        while let Some(row) = rows.next().await? {
            tails.insert(
                u64::try_from(row.get::<i64>(0)?)?,
                serde_json::from_str(&row.get::<String>(1)?)?,
            );
        }
        Ok(tails)
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.save_pending_beta_text",
        skip_all,
        err
    )]
    pub async fn save_pending_beta_text(
        &self,
        chat: i64,
        cur: &str,
        agent: u64,
        remaining: &[String],
    ) -> anyhow::Result<()> {
        self.connection.lock().await.execute("INSERT INTO beta_pending_text(chat_id,revision,agent,remaining)
            VALUES(?1,?2,?3,?4) ON CONFLICT(chat_id,revision,agent) DO UPDATE SET remaining=excluded.remaining",
            params![chat,cur,i64::try_from(agent)?,serde_json::to_string(remaining)?]).await?;
        Ok(())
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.mark_beta_delivered",
        skip_all,
        err
    )]
    pub async fn mark_beta_delivered(
        &self,
        chat: i64,
        cur: &str,
        ids: &[u64],
    ) -> anyhow::Result<()> {
        let ids: Vec<i64> = ids
            .iter()
            .copied()
            .map(i64::try_from)
            .collect::<Result<_, _>>()?;
        let ids = serde_json::to_string(&ids)?;
        let connection = self.connection.lock().await;
        let tx = connection.transaction().await?;
        tx.execute(
            "INSERT OR IGNORE INTO beta_deliveries(chat_id,revision,agent)
                    SELECT ?1, ?2, value FROM json_each(?3)",
            params![chat, cur, ids.as_str()],
        )
        .await?;
        tx.execute(
            "DELETE FROM beta_pending_text WHERE chat_id=?1 AND revision=?2
                    AND agent IN (SELECT value FROM json_each(?3))",
            params![chat, cur, ids.as_str()],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.beta_report", skip_all, err)]
    pub async fn beta_report(
        &self,
        prev: &str,
        cur: &str,
        id: u64,
        model: &str,
        prompt_version: &str,
    ) -> anyhow::Result<Option<String>> {
        self.optional_string(
            "SELECT report FROM beta_reports WHERE previous=?1 AND current=?2 AND agent=?3 AND model=?4 AND prompt_version=?5",
            params![prev, cur, i64::try_from(id)?, model, prompt_version],
        )
        .await
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.save_beta_report", skip_all, err)]
    pub async fn save_beta_report(
        &self,
        prev: &str,
        cur: &str,
        id: u64,
        model: &str,
        prompt_version: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        self.connection.lock().await
            .execute(
                "INSERT OR IGNORE INTO beta_reports(previous,current,agent,model,prompt_version,report)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                params![prev, cur, i64::try_from(id)?, model, prompt_version, text],
            )
            .await?;
        Ok(())
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.set_cookie", skip_all, err)]
    pub async fn set_cookie(&self, cookie: &str) -> anyhow::Result<()> {
        let conn = self.connection.lock().await;
        let tx = conn.transaction().await?;
        tx.execute("DELETE FROM cookies", ()).await?;
        tx.execute(
            "INSERT INTO cookies(cookie_string) VALUES (?1)",
            params![cookie],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.add_user", skip_all, err)]
    pub async fn add_user(
        &self,
        chat_id: i64,
        telegram_user_id: i64,
        uid: &str,
        nickname: Option<&str>,
    ) -> anyhow::Result<()> {
        self.connection
            .lock()
            .await
            .execute(
                "INSERT INTO users(chat_id,telegram_user_id,uid,nickname,registered_at)
                 VALUES (?1,?2,?3,?4,datetime('now'))
                 ON CONFLICT(chat_id, uid) DO UPDATE SET
                   telegram_user_id=excluded.telegram_user_id,
                   nickname=COALESCE(excluded.nickname, users.nickname)",
                params![chat_id, telegram_user_id, uid, nickname],
            )
            .await?;
        Ok(())
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.purge_unreachable_chat",
        skip_all,
        err
    )]
    pub async fn purge_unreachable_chat(&self, chat_id: i64) -> anyhow::Result<()> {
        let conn = self.connection.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        tx.execute("DELETE FROM users WHERE chat_id=?1", [chat_id])
            .await?;
        tx.execute("DELETE FROM revision_cursors WHERE chat_id=?1", [chat_id])
            .await?;
        tx.execute("DELETE FROM beta_pending_text WHERE chat_id=?1", [chat_id])
            .await?;
        tx.execute("DELETE FROM beta_deliveries WHERE chat_id=?1", [chat_id])
            .await?;
        tx.execute(
            "UPDATE chat_features SET diff=0 WHERE chat_id=?1",
            [chat_id],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.migrate_chat", skip_all, err)]
    pub async fn migrate_chat(&self, old_chat_id: i64, new_chat_id: i64) -> anyhow::Result<()> {
        if old_chat_id == new_chat_id {
            return Ok(());
        }
        let conn = self.connection.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        for table in [
            "users",
            "chat_features",
            "revision_cursors",
            "promo_chat_baselines",
            "promo_announcements",
            "checkpoints_posted",
            "season_announcements",
            "beta_deliveries",
            "beta_pending_text",
            "prompt_turns",
        ] {
            tx.execute(
                &format!("UPDATE OR IGNORE {table} SET chat_id=?2 WHERE chat_id=?1"),
                params![old_chat_id, new_chat_id],
            )
            .await?;
            tx.execute(
                &format!("DELETE FROM {table} WHERE chat_id=?1"),
                [old_chat_id],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.fill_nickname", skip_all, err)]
    pub async fn fill_nickname(&self, user: &UserRow, nickname: &str) -> anyhow::Result<()> {
        self.connection
            .lock()
            .await
            .execute(
                "UPDATE users SET nickname=?1 WHERE id=?2 AND chat_id=?3 AND uid=?4
             AND (nickname IS NULL OR nickname='')",
                params![nickname, user.id, user.chat_id, user.uid.as_str()],
            )
            .await?;
        Ok(())
    }

    #[tracing::instrument(target = "rustverse::bot", name = "db.remove_user", skip_all, err)]
    pub async fn remove_user(&self, chat_id: i64, uid: &str) -> anyhow::Result<bool> {
        Ok(self
            .connection
            .lock()
            .await
            .execute(
                "DELETE FROM users WHERE chat_id=?1 AND uid=?2",
                params![chat_id, uid],
            )
            .await?
            > 0)
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.get_users_by_chat",
        skip_all,
        err
    )]
    pub async fn get_users_by_chat(&self, chat_id: i64) -> anyhow::Result<Vec<UserRow>> {
        self.users(
            "SELECT chat_id,id,uid,nickname FROM users WHERE chat_id=?1 ORDER BY id",
            params![chat_id],
        )
        .await
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.get_all_users", skip_all, err)]
    pub async fn get_all_users(&self) -> anyhow::Result<Vec<UserRow>> {
        self.users("SELECT chat_id,id,uid,nickname FROM users ORDER BY id", ())
            .await
    }
    async fn users(
        &self,
        sql: &str,
        args: impl libsql::params::IntoParams,
    ) -> anyhow::Result<Vec<UserRow>> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query(sql, args).await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push(UserRow {
                chat_id: r.get(0)?,
                id: r.get(1)?,
                uid: r.get(2)?,
                nickname: r.get(3)?,
            });
        }
        Ok(out)
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.find_uid_by_nickname",
        skip_all,
        err
    )]
    pub async fn find_uid_by_nickname(
        &self,
        chat_id: i64,
        nickname: &str,
    ) -> anyhow::Result<Option<String>> {
        let target = nickname.to_lowercase();
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT uid, nickname FROM users WHERE chat_id=?1 AND nickname IS NOT NULL ORDER BY id",
                params![chat_id],
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let candidate: String = row.get(1)?;
            if candidate.to_lowercase() == target {
                return Ok(Some(row.get(0)?));
            }
        }
        Ok(None)
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.get_user", skip_all, err)]
    pub async fn get_user(&self, chat_id: i64, uid: &str) -> anyhow::Result<Option<UserRow>> {
        Ok(self
            .users(
                "SELECT chat_id,id,uid,nickname FROM users WHERE chat_id=?1 AND uid=?2",
                params![chat_id, uid],
            )
            .await?
            .into_iter()
            .next())
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.get_distinct_chats",
        skip_all,
        err
    )]
    pub async fn get_distinct_chats(&self) -> anyhow::Result<Vec<i64>> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query("SELECT DISTINCT chat_id FROM users", ()).await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push(r.get(0)?);
        }
        Ok(out)
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.insert_result", skip_all, err)]
    pub async fn insert_result(
        &self,
        uid: &str,
        endgame_type: &str,
        season_start: &str,
        season_end: &str,
        total_score: i64,
        data_json: &str,
    ) -> anyhow::Result<()> {
        // Only consecutive equal battle snapshots are redundant. A → B → A is a real change.
        // Volatile server percentile fields drift between polls without a new battle;
        // refresh the latest row's JSON in place so personal cards show the fresh percentile.
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT id,season_end,total_score,data_json FROM endgame_results
                 WHERE uid=?1 AND endgame_type=?2 AND season_start=?3 ORDER BY id DESC LIMIT 1",
                params![uid, endgame_type, season_start],
            )
            .await?;
        let latest = match rows.next().await? {
            Some(row) => Some((
                row.get::<i64>(0)?,
                row.get::<String>(1)?,
                row.get::<i64>(2)?,
                row.get::<String>(3)?,
            )),
            None => None,
        };
        drop(rows);
        if let Some((id, prev_end, prev_score, prev_json)) = latest
            && prev_end == season_end
            && prev_score == total_score
            && (prev_json == data_json
                || battle_snapshot_identity(&prev_json) == battle_snapshot_identity(data_json))
        {
            if prev_json != data_json && should_refresh_volatile_fields(&prev_json, data_json) {
                conn.execute(
                    "UPDATE endgame_results SET data_json=?1 WHERE id=?2",
                    params![data_json, id],
                )
                .await?;
            }
            return Ok(());
        }
        conn.execute(
            "INSERT INTO endgame_results(uid,endgame_type,season_start,season_end,total_score,data_json)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![uid, endgame_type, season_start, season_end, total_score, data_json],
        )
        .await?;
        Ok(())
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.get_latest_results",
        skip_all,
        err
    )]
    pub async fn get_latest_results(
        &self,
        chat_id: i64,
        endgame_type: &str,
        season_start: &str,
    ) -> anyhow::Result<Vec<LeaderboardEntry>> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query(
            "SELECT r.uid,u.nickname,r.total_score,r.data_json,r.season_end,r.fetched_at FROM users u
             JOIN endgame_results r ON r.id=(SELECT MAX(x.id) FROM endgame_results x
                 WHERE x.uid=u.uid AND x.endgame_type=?2 AND x.season_start=?3)
             WHERE u.chat_id=?1 ORDER BY r.uid",
            params![chat_id, endgame_type, season_start],
        ).await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            let Some((total_score, details)) =
                leaderboard_score(endgame_type, r.get(2)?, &r.get::<String>(3)?)
            else {
                continue;
            };
            out.push(LeaderboardEntry {
                uid: r.get(0)?,
                nickname: r.get(1)?,
                total_score,
                details,
                season_end: r.get(4)?,
                fetched_at: r.get(5)?,
            });
        }
        out.sort_by_key(|entry| std::cmp::Reverse(entry.total_score));
        Ok(out)
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.latest_leaderboard",
        skip_all,
        err
    )]
    pub async fn latest_leaderboard(
        &self,
        chat_id: i64,
        endgame_type: &str,
    ) -> anyhow::Result<Option<(String, Vec<LeaderboardEntry>)>> {
        let seasons = {
            let conn = self.connection.lock().await;
            let mut rows = conn.query(
                "SELECT DISTINCT r.season_start FROM users u JOIN endgame_results r ON r.uid=u.uid
                 WHERE u.chat_id=?1 AND r.endgame_type=?2 AND r.season_start<>''
                 ORDER BY r.season_start DESC", params![chat_id,endgame_type]).await?;
            let mut seasons = Vec::new();
            while let Some(row) = rows.next().await? {
                seasons.push(row.get::<String>(0)?);
            }
            seasons
        };
        for season in seasons {
            let entries = self
                .get_latest_results(chat_id, endgame_type, &season)
                .await?;
            if !entries.is_empty() {
                return Ok(Some((season, entries)));
            }
        }
        Ok(None)
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.checkpoint_candidates",
        skip_all,
        err
    )]
    pub async fn checkpoint_candidates(
        &self,
        kind: &str,
        earliest: &str,
        latest: &str,
        label: &str,
    ) -> anyhow::Result<Vec<(i64, String)>> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query(
            "SELECT DISTINCT u.chat_id, r.season_start FROM users u JOIN endgame_results r ON r.uid=u.uid
             WHERE r.endgame_type=?1 AND r.season_start BETWEEN ?2 AND ?3
             AND NOT EXISTS (SELECT 1 FROM checkpoints_posted p WHERE p.chat_id=u.chat_id
                 AND p.endgame_type=r.endgame_type AND p.season_start=r.season_start AND p.checkpoint=?4)
             ORDER BY u.chat_id, r.season_start", params![kind, earliest, latest, label]).await?;
        let mut candidates = Vec::new();
        while let Some(row) = rows.next().await? {
            candidates.push((row.get(0)?, row.get(1)?));
        }
        Ok(candidates)
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.find_latest_result",
        skip_all,
        err
    )]
    pub async fn find_latest_result<T>(
        &self,
        uid: &str,
        endgame_type: &str,
        select: impl Fn(SeasonResult) -> Option<T>,
    ) -> anyhow::Result<Option<T>> {
        // Walk the existing (uid, endgame_type, season_start, rowid) index backwards.
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT season_start,total_score,data_json FROM endgame_results
                 WHERE uid=?1 AND endgame_type=?2 ORDER BY season_start DESC, id DESC",
                params![uid, endgame_type],
            )
            .await?;
        while let Some(row) = rows.next().await? {
            if let Some(value) = select(SeasonResult::from_row(&row)?) {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.previous_result", skip_all, err)]
    pub async fn previous_result(
        &self,
        uid: &str,
        endgame_type: &str,
        before: &str,
    ) -> anyhow::Result<Option<SeasonResult>> {
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT season_start,total_score,data_json FROM endgame_results
             WHERE uid=?1 AND endgame_type=?2 AND season_start<>'' AND season_start<?3
             ORDER BY season_start DESC, id DESC LIMIT 1",
                params![uid, endgame_type, before],
            )
            .await?;
        rows.next()
            .await?
            .as_ref()
            .map(SeasonResult::from_row)
            .transpose()
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.cache_avatars", skip_all, err)]
    pub async fn cache_avatars(&self, uid: &str, names: &[(i64, &str)]) -> anyhow::Result<()> {
        let conn = self.connection.lock().await;
        let tx = conn.transaction().await?;
        for (id, name) in names {
            tx.execute("INSERT OR REPLACE INTO avatar_cache(uid,avatar_id,name,updated_at) VALUES(?1,?2,?3,datetime('now'))",params![uid,*id,*name]).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.resolve_avatar_name",
        skip_all,
        err
    )]
    pub async fn resolve_avatar_name(
        &self,
        uid: &str,
        avatar_id: i64,
    ) -> anyhow::Result<Option<String>> {
        self.optional_string(
            "SELECT name FROM avatar_cache WHERE uid=?1 AND avatar_id=?2 AND name<>''",
            params![uid, avatar_id],
        )
        .await
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.is_checkpoint_posted",
        skip_all,
        err
    )]
    pub async fn is_checkpoint_posted(
        &self,
        chat_id: i64,
        endgame_type: &str,
        season_start: &str,
        checkpoint: &str,
    ) -> anyhow::Result<bool> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query("SELECT EXISTS(SELECT 1 FROM checkpoints_posted WHERE chat_id=?1 AND endgame_type=?2 AND season_start=?3 AND checkpoint=?4)",params![chat_id,endgame_type,season_start,checkpoint]).await?;
        Ok(rows
            .next()
            .await?
            .context("checkpoint existence query returned no row")?
            .get::<i64>(0)?
            != 0)
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.mark_checkpoint_posted",
        skip_all,
        err
    )]
    pub async fn mark_checkpoint_posted(
        &self,
        chat_id: i64,
        endgame_type: &str,
        season_start: &str,
        checkpoint: &str,
    ) -> anyhow::Result<()> {
        self.connection.lock().await.execute("INSERT OR IGNORE INTO checkpoints_posted(chat_id,endgame_type,season_start,checkpoint) VALUES(?1,?2,?3,?4)",params![chat_id,endgame_type,season_start,checkpoint]).await?;
        Ok(())
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.is_season_announcement_posted",
        skip_all,
        err
    )]
    pub async fn is_season_announcement_posted(
        &self,
        chat_id: i64,
        event_kind: &str,
        season_id: &str,
    ) -> anyhow::Result<bool> {
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT EXISTS(SELECT 1 FROM season_announcements
             WHERE chat_id=?1 AND event_kind=?2 AND season_id=?3)",
                params![chat_id, event_kind, season_id],
            )
            .await?;
        Ok(rows
            .next()
            .await?
            .context("season announcement existence query returned no row")?
            .get::<i64>(0)?
            != 0)
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.mark_season_announcement_posted",
        skip_all,
        err
    )]
    pub async fn mark_season_announcement_posted(
        &self,
        chat_id: i64,
        event_kind: &str,
        season_id: &str,
        starts_at: &str,
    ) -> anyhow::Result<()> {
        self.connection
            .lock()
            .await
            .execute(
                "INSERT OR IGNORE INTO season_announcements
             (chat_id,event_kind,season_id,starts_at) VALUES(?1,?2,?3,?4)",
                params![chat_id, event_kind, season_id, starts_at],
            )
            .await?;
        Ok(())
    }
    /// Seed newly registered chats from the first successful poll, including an empty list.
    /// Only confirmed Telegram deliveries belong in promo_announcements.
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.pending_promo_announcements",
        skip_all,
        err
    )]
    pub async fn pending_promo_announcements(
        &self,
        active_codes: &[&str],
    ) -> anyhow::Result<HashMap<String, Vec<i64>>> {
        let codes = serde_json::to_string(active_codes)?;
        let conn = self.connection.lock().await;
        conn.execute(
            "INSERT OR IGNORE INTO promo_chat_baselines(chat_id, codes_json)
             SELECT DISTINCT chat_id, ?1 FROM users",
            [codes.as_str()],
        )
        .await?;
        let mut rows = conn
            .query(
                "SELECT active.value, b.chat_id
             FROM promo_chat_baselines b CROSS JOIN json_each(?1) active
             WHERE EXISTS (SELECT 1 FROM users WHERE chat_id = b.chat_id)
               AND NOT EXISTS (SELECT 1 FROM json_each(b.codes_json) initial
                               WHERE initial.value = active.value COLLATE NOCASE)
               AND NOT EXISTS (SELECT 1 FROM promo_announcements sent
                               WHERE sent.chat_id = b.chat_id AND sent.code = active.value)
             ORDER BY b.chat_id",
                [codes.as_str()],
            )
            .await?;
        let mut pending = HashMap::<String, Vec<i64>>::new();
        while let Some(row) = rows.next().await? {
            pending.entry(row.get(0)?).or_default().push(row.get(1)?);
        }
        Ok(pending)
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.mark_promo_announced",
        skip_all,
        err
    )]
    pub async fn mark_promo_announced(&self, chat: i64, code: &str) -> anyhow::Result<()> {
        self.connection
            .lock()
            .await
            .execute(
                "INSERT OR IGNORE INTO promo_announcements(chat_id, code) VALUES (?1, ?2)",
                params![chat, code],
            )
            .await?;
        Ok(())
    }

    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.cache_season_events",
        skip_all,
        err
    )]
    pub async fn cache_season_events(&self, events: &[SeasonEvent]) -> anyhow::Result<()> {
        let conn = self.connection.lock().await;
        let tx = conn.transaction().await?;
        // Both Nanoka indexes were fetched successfully before this method is
        // called, so replacing this small cache keeps it authoritative.
        tx.execute("DELETE FROM season_events", ()).await?;
        for event in events {
            tx.execute(
                "INSERT INTO season_events(endgame_type,season_id,starts_at,ends_at,name,observed_at)
                 VALUES(?1,?2,?3,?4,?5,datetime('now'))
                 ON CONFLICT(endgame_type,season_id) DO UPDATE SET
                   starts_at=excluded.starts_at, ends_at=excluded.ends_at,
                   name=excluded.name, observed_at=datetime('now')",
                params![
                    event.endgame_type.clone(),
                    event.season_id.clone(),
                    event.starts_at.clone(),
                    event.ends_at.clone(),
                    event.name.clone()
                ],
            ).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.next_season_event",
        skip_all,
        err
    )]
    pub async fn next_season_event(
        &self,
        endgame_type: &str,
        after: &str,
    ) -> anyhow::Result<Option<SeasonEvent>> {
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT endgame_type,season_id,starts_at,ends_at,name FROM season_events
             WHERE endgame_type=?1 AND starts_at>?2 ORDER BY starts_at LIMIT 1",
                params![endgame_type, after],
            )
            .await?;
        rows.next()
            .await?
            .map(|row| {
                Ok(SeasonEvent {
                    endgame_type: row.get(0)?,
                    season_id: row.get(1)?,
                    starts_at: row.get(2)?,
                    ends_at: row.get(3)?,
                    name: row.get(4)?,
                })
            })
            .transpose()
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.active_season_events",
        skip_all,
        err
    )]
    pub async fn active_season_events(&self, now: &str) -> anyhow::Result<Vec<SeasonEvent>> {
        let conn = self.connection.lock().await;
        let mut rows = conn.query(
            "SELECT endgame_type,season_id,starts_at,ends_at,name FROM season_events
             WHERE starts_at<=?1 AND (ends_at IS NULL OR ends_at>?1) ORDER BY endgame_type,starts_at DESC",
            params![now],
        ).await?;
        let mut events = Vec::new();
        while let Some(row) = rows.next().await? {
            events.push(SeasonEvent {
                endgame_type: row.get(0)?,
                season_id: row.get(1)?,
                starts_at: row.get(2)?,
                ends_at: row.get(3)?,
                name: row.get(4)?,
            });
        }
        Ok(events)
    }
    #[tracing::instrument(
        target = "rustverse::bot",
        name = "db.cleanup_old_results",
        skip_all,
        err
    )]
    pub async fn cleanup_old_results(&self, retention_days: i64) -> anyhow::Result<usize> {
        if retention_days <= 0 {
            bail!("retention_days must be greater than zero");
        }
        let changed = self.connection.lock().await.execute(
            "DELETE FROM endgame_results
             WHERE fetched_at < datetime('now','-' || ?1 || ' days')
             AND id NOT IN (SELECT MAX(id) FROM endgame_results GROUP BY uid,endgame_type,season_start)",
            params![retention_days],
        ).await?;
        usize::try_from(changed).context("affected row count is too large")
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.web_chats", skip_all, err)]
    pub async fn web_chats(&self) -> anyhow::Result<Vec<WebChatSummary>> {
        let conn = self.connection.lock().await;
        let mut rows = conn
            .query(
                "SELECT u.chat_id,COUNT(*),NULLIF(TRIM(f.title),'')
                 FROM users u LEFT JOIN chat_features f ON f.chat_id=u.chat_id
                 WHERE u.chat_id<0 GROUP BY u.chat_id ORDER BY u.chat_id",
                (),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push(WebChatSummary {
                chat_id: r.get(0)?,
                user_count: r.get(1)?,
                title: r.get(2)?,
            });
        }
        Ok(out)
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.web_leaderboard", skip_all, err)]
    pub async fn web_leaderboard(
        &self,
        chat_id: i64,
        endgame_type: &str,
    ) -> anyhow::Result<Vec<WebLeaderboardEntry>> {
        // A private Telegram chat ID is the participant's user ID.
        if chat_id >= 0 {
            return Ok(Vec::new());
        }
        let Some((season_start, entries)) = self.latest_leaderboard(chat_id, endgame_type).await?
        else {
            return Ok(Vec::new());
        };
        Ok(entries
            .into_iter()
            .map(|entry| WebLeaderboardEntry {
                uid: entry.uid,
                nickname: entry.nickname,
                total_score: entry.total_score.into(),
                season_start: season_start.clone(),
                season_end: entry.season_end,
                fetched_at: entry.fetched_at,
            })
            .collect())
    }
    #[tracing::instrument(target = "rustverse::bot", name = "db.web_history", skip_all, err)]
    pub async fn web_history(
        &self,
        uid: &str,
        kind: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<WebHistoryEntry>> {
        let limit = i64::try_from(limit)?;
        let conn = self.connection.lock().await;
        let mut rows = match kind {
            Some(kind) => {
                conn.query(
                    "SELECT endgame_type,season_start,season_end,total_score,fetched_at FROM
                     (SELECT id,endgame_type,season_start,season_end,total_score,fetched_at FROM endgame_results
                      WHERE uid=?1 AND endgame_type=?2 ORDER BY id DESC LIMIT ?3)
                     ORDER BY id ASC",
                    params![uid, kind, limit],
                )
                .await?
            }
            None => {
                conn.query(
                    "SELECT endgame_type,season_start,season_end,total_score,fetched_at FROM
                     (SELECT id,endgame_type,season_start,season_end,total_score,fetched_at FROM endgame_results
                      WHERE uid=?1 ORDER BY id DESC LIMIT ?2)
                     ORDER BY id ASC",
                    params![uid, limit],
                )
                .await?
            }
        };
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push(WebHistoryEntry {
                endgame_type: r.get(0)?,
                season_start: r.get(1)?,
                season_end: r.get(2)?,
                total_score: r.get(3)?,
                fetched_at: r.get(4)?,
            });
        }
        Ok(out)
    }
}

fn should_refresh_volatile_fields(previous_json: &str, next_json: &str) -> bool {
    let (Ok(prev), Ok(next)) = (
        serde_json::from_str::<serde_json::Value>(previous_json),
        serde_json::from_str::<serde_json::Value>(next_json),
    ) else {
        return false;
    };
    // Never overwrite a renderable percentile with a null/missing percentile.
    for ptr in ["/rank_percent", "/hard_rank_percent", "/brief/rank_percent"] {
        let prev_has = prev.pointer(ptr).is_some_and(|v| !v.is_null());
        let next_has = next.pointer(ptr).is_some_and(|v| !v.is_null());
        if prev_has && !next_has {
            return false;
        }
    }
    true
}

fn battle_snapshot_identity(data_json: &str) -> serde_json::Value {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(data_json) else {
        return serde_json::Value::String(data_json.to_owned());
    };
    if let Some(obj) = value.as_object_mut() {
        for volatile in [
            "rank_percent",
            "hard_rank_percent",
            "nick_name",
            "avatar_icon",
        ] {
            obj.remove(volatile);
        }
        if let Some(brief) = obj
            .get_mut("brief")
            .and_then(serde_json::Value::as_object_mut)
        {
            brief.remove("rank_percent");
        }
    }
    value
}

#[derive(Debug, Clone)]
pub struct UserRow {
    pub chat_id: i64,
    pub id: i64,
    pub uid: String,
    pub nickname: Option<String>,
}
#[derive(Debug, Clone)]
pub struct LeaderboardEntry {
    pub uid: String,
    pub nickname: Option<String>,
    pub total_score: u32,
    pub details: LeaderboardDetails,
    pub season_end: String,
    pub fetched_at: String,
}

#[derive(Debug, Clone)]
pub enum LeaderboardDetails {
    DeadlyAssault {
        stars: u8,
        hard_stars: u8,
        normal_score: u32,
        hard_score: u32,
    },
    Shiyu {
        rating: Option<String>,
    },
}

// The stored score is the normal-mode score. Only rankings add the hard rooms.
fn leaderboard_score(kind: &str, score: i64, data_json: &str) -> Option<(u32, LeaderboardDetails)> {
    use rustverse::models::zzz::{ZZZDeadlyAssault, ZZZShiyuDefense};
    match kind {
        "deadly_assault" => {
            let mut data: ZZZDeadlyAssault = serde_json::from_str(data_json).ok()?;
            data.total_score.get_or_insert(score);
            let details = LeaderboardDetails::DeadlyAssault {
                stars: data.total_star.unwrap_or_default().try_into().ok()?,
                hard_stars: data.hard_stars().try_into().ok()?,
                normal_score: data.normal_score().try_into().ok()?,
                hard_score: data.hard_score().try_into().ok()?,
            };
            Some((data.leaderboard_score().try_into().ok()?, details))
        }
        "shiyu_defense" => {
            let data: ZZZShiyuDefense = serde_json::from_str(data_json).ok()?;
            // Older season-only snapshots have a default score of zero.
            if score == 0 && data.brief.as_ref().and_then(|b| b.score).is_none() {
                return None;
            }
            let rating = data
                .brief
                .and_then(|b| b.rating)
                .filter(|s| !s.trim().is_empty());
            Some((score.try_into().ok()?, LeaderboardDetails::Shiyu { rating }))
        }
        _ => None,
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebChatSummary {
    pub chat_id: i64,
    pub user_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebLeaderboardEntry {
    pub uid: String,
    pub nickname: Option<String>,
    pub total_score: i64,
    pub season_start: String,
    pub season_end: String,
    pub fetched_at: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebHistoryEntry {
    pub endgame_type: String,
    pub season_start: String,
    pub season_end: String,
    pub total_score: i64,
    pub fetched_at: String,
}
#[derive(Debug, Clone)]
pub struct SeasonResult {
    pub season_start: String,
    pub total_score: i64,
    pub data_json: String,
}

impl SeasonResult {
    fn from_row(row: &libsql::Row) -> anyhow::Result<Self> {
        Ok(Self {
            season_start: row.get(0)?,
            total_score: row.get(1)?,
            data_json: row.get(2)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rollback_cannot_undo_an_independent_registration() {
        let db = Db::new_test().await.unwrap();
        let conn = db.connection.lock().await;
        let tx = conn.transaction().await.unwrap();
        let write = db.add_user(-1, 2, "111", None);
        tokio::pin!(write);
        assert!(futures_util::poll!(&mut write).is_pending());
        tx.rollback().await.unwrap();
        drop(conn);
        write.await.unwrap();
        assert!(db.get_user(-1, "111").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn late_nickname_only_updates_the_original_registration() {
        let db = Db::new_test().await.unwrap();
        db.add_user(-1, 1, "111", None).await.unwrap();
        let old = db.get_all_users().await.unwrap().remove(0);
        db.remove_user(-1, "111").await.unwrap();
        db.fill_nickname(&old, "Old").await.unwrap();
        assert!(db.get_distinct_chats().await.unwrap().is_empty());
        db.add_user(-1, 1, "111", None).await.unwrap();
        db.fill_nickname(&old, "Old").await.unwrap();
        let current = db.get_user(-1, "111").await.unwrap().unwrap();
        assert!(current.nickname.is_none());
        db.fill_nickname(&current, "New").await.unwrap();
        db.fill_nickname(&current, "Stale").await.unwrap();
        assert_eq!(
            db.get_user(-1, "111")
                .await
                .unwrap()
                .unwrap()
                .nickname
                .as_deref(),
            Some("New")
        );
    }

    #[tokio::test]
    async fn legacy_upgrade_and_retention_keep_the_latest_state_per_season() {
        let database = Builder::new_local(":memory:").build().await.unwrap();
        let conn = database.connect().unwrap();
        conn.execute_batch(
            "CREATE TABLE endgame_results (
                id INTEGER PRIMARY KEY, uid TEXT, endgame_type TEXT, season_start TEXT,
                season_end TEXT, total_score INTEGER, data_json TEXT, fetched_at TEXT);
             INSERT INTO endgame_results VALUES
                (1,'111','shiyu_defense','01','end',10,'{}','2000-01-01'),
                (2,'111','shiyu_defense','01','end',20,'{}','2000-01-02'),
                (3,'111','shiyu_defense','01','end',10,'{}','2000-01-03'),
                (4,'111','shiyu_defense','02','end',30,'{}','2000-01-04');",
        )
        .await
        .unwrap();
        let db = Db {
            connection: tokio::sync::Mutex::new(conn),
        };
        db.migrate().await.unwrap();
        assert_eq!(db.web_history("111", None, 10).await.unwrap().len(), 4);
        assert_eq!(db.cleanup_old_results(90).await.unwrap(), 2);
        let rows = db.web_history("111", None, 10).await.unwrap();
        assert_eq!(
            rows.iter().map(|r| r.total_score).collect::<Vec<_>>(),
            [10, 30]
        );
    }

    #[tokio::test]
    async fn v20_upgrade_preserves_snapshots_and_allows_return_to_an_earlier_score() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("v20.db").display());
        let db = Db::connect(&url).await.unwrap();
        let kind = "shiyu_defense";
        db.add_user(-1, 1, "111", None).await.unwrap();
        db.insert_result("111", kind, "season", "end", 10, "{}")
            .await
            .unwrap();
        db.connection
            .lock()
            .await
            .execute_batch(
                "CREATE UNIQUE INDEX idx_results_snapshot_unique ON endgame_results(
                uid,endgame_type,season_start,season_end,total_score,data_json);
             PRAGMA user_version=20;",
            )
            .await
            .unwrap();
        drop(db);
        let db = Db::connect(&url).await.unwrap();
        for score in [10, 20, 20, 10, 10] {
            db.insert_result("111", kind, "season", "end", score, "{}")
                .await
                .unwrap();
        }
        assert_eq!(
            db.web_leaderboard(-1, kind).await.unwrap()[0].total_score,
            10
        );
        let rows = db.web_history("111", None, 10).await.unwrap();
        assert_eq!(
            rows.iter().map(|r| r.total_score).collect::<Vec<_>>(),
            [10, 20, 10]
        );
    }

    #[tokio::test]
    async fn history_filters_before_limiting_and_empty_seasons_do_not_hide_rankings() {
        let db = Db::new_test().await.unwrap();
        let kind = "shiyu_defense";
        db.add_user(-1, 1, "111", None).await.unwrap();
        db.insert_result("111", kind, "01", "end", 11, "{}")
            .await
            .unwrap();
        db.insert_result("111", kind, "02", "end", 0, r#"{"brief":null}"#)
            .await
            .unwrap();
        db.insert_result("111", "deadly_assault", "03", "end", 42, "{}")
            .await
            .unwrap();
        let history = db.web_history("111", Some(kind), 2).await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|row| row.endgame_type == kind));
        assert_eq!(
            db.web_leaderboard(-1, kind).await.unwrap()[0].season_start,
            "01"
        );
        assert!(
            db.get_latest_results(-1, kind, "02")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn shiyu_layer_order_does_not_change_snapshot_identity() {
        let db = Db::new_test().await.unwrap();
        for raw in [
            r#"{"first_layer_detail":{},"fourth_layer_detail":{}}"#,
            r#"{"fourth_layer_detail":{},"first_layer_detail":{}}"#,
        ] {
            let data: rustverse::models::zzz::ZZZShiyuDefense = serde_json::from_str(raw).unwrap();
            db.insert_result(
                "111",
                "shiyu_defense",
                "01",
                "end",
                40,
                &serde_json::to_string(&data).unwrap(),
            )
            .await
            .unwrap();
        }
        assert_eq!(db.web_history("111", None, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn season_index_cache_is_normalized_and_replaced() {
        let db = Db::new_test().await.unwrap();
        let first = SeasonEvent {
            endgame_type: "deadly_assault".into(),
            season_id: "69041".into(),
            starts_at: "2026-07-25T22:00:00+00:00".into(),
            ends_at: None,
            name: "First".into(),
        };
        let changed = SeasonEvent {
            name: "Corrected".into(),
            ..first.clone()
        };
        db.cache_season_events(&[first, changed]).await.unwrap();
        let event = db
            .next_season_event("deadly_assault", "2026-07-24T00:00:00+00:00")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.name, "Corrected");

        db.cache_season_events(&[]).await.unwrap();
        assert!(
            db.next_season_event("deadly_assault", "2026-07-24T00:00:00+00:00")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn accepts_local_file_urls_and_rejects_remote_urls() {
        let db = Db::connect("file::memory:").await.unwrap();
        assert!(db.get_all_users().await.unwrap().is_empty());

        let error = Db::connect("libsql://example.invalid")
            .await
            .err()
            .expect("remote databases must be rejected");
        assert!(error.to_string().contains("local file: URL"));
    }

    #[tokio::test]
    async fn v19_retires_roster_collection_and_preserves_player_results() {
        for version in [17, 18] {
            let db = Db::new_test().await.unwrap();
            db.add_user(10, 1, "111", Some("Player")).await.unwrap();
            db.cache_avatars("111", &[(1, "Agent"), (2, "")])
                .await
                .unwrap();
            db.insert_result("111", "deadly_assault", "first", "end", 10, "{}")
                .await
                .unwrap();
            db.connection
                .lock()
                .await
                .execute_batch(
                    "CREATE VIEW played_agents AS SELECT uid FROM endgame_results;
                 CREATE TRIGGER collect_played_agents AFTER INSERT ON endgame_results BEGIN
                     INSERT OR IGNORE INTO avatar_cache(uid,avatar_id,name) VALUES(NEW.uid,42,'');
                 END;",
                )
                .await
                .unwrap();
            if version == 18 {
                db.connection.lock().await.execute_batch(
                    "CREATE TABLE used_agents(uid TEXT, avatar_id INTEGER, PRIMARY KEY(uid,avatar_id));
                     CREATE TRIGGER cache_used_agent AFTER INSERT ON used_agents BEGIN
                         INSERT OR IGNORE INTO avatar_cache(uid,avatar_id,name) VALUES(NEW.uid,NEW.avatar_id,'');
                     END;"
                ).await.unwrap();
            }
            db.connection
                .lock()
                .await
                .execute(&format!("PRAGMA user_version={version}"), ())
                .await
                .unwrap();
            db.migrate().await.unwrap();

            let mut state = db
                .connection
                .lock()
                .await
                .query(
                    "SELECT user_version,(SELECT count(*) FROM sqlite_master WHERE name IN
                 ('played_agents','used_agents','collect_played_agents','cache_used_agent'))
                 FROM pragma_user_version",
                    (),
                )
                .await
                .unwrap();
            let row = state.next().await.unwrap().unwrap();
            assert_eq!(
                (row.get::<i64>(0).unwrap(), row.get::<i64>(1).unwrap()),
                (SCHEMA_VERSION, 0)
            );
            assert!(db.get_user(10, "111").await.unwrap().is_some());
            assert_eq!(
                db.resolve_avatar_name("111", 1).await.unwrap().as_deref(),
                Some("Agent")
            );
            assert_eq!(db.resolve_avatar_name("111", 2).await.unwrap(), None);
            db.insert_result("111", "deadly_assault", "second", "end", 20, "{}")
                .await
                .unwrap();
            assert_eq!(db.web_history("111", None, 10).await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn migrations_and_core_queries_work_in_memory() {
        let db = Db::new_test().await.unwrap();
        db.add_user(10, 1, "123456789", Some("Alice"))
            .await
            .unwrap();
        db.insert_result("123456789", "deadly_assault", "2026-07-01", "end", 10, "{}")
            .await
            .unwrap();
        db.insert_result("123456789", "deadly_assault", "2026-07-01", "end", 10, "{}")
            .await
            .unwrap();
        assert_eq!(db.get_users_by_chat(10).await.unwrap().len(), 1);
        assert_eq!(
            db.get_latest_results(10, "deadly_assault", "2026-07-01")
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.web_history("123456789", None, 10).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn shiyu_scores_without_ratings_count_in_both_rankings() {
        let db = Db::new_test().await.unwrap();
        let kind = "shiyu_defense";
        let season = "2026-12-04 04:00:00";
        for (uid, score, json) in [
            ("111111", 32_000, r#"{"brief":{"score":32000}}"#),
            ("222222", 0, r#"{"brief":{"score":0,"rating":null}}"#),
            ("333333", 0, r#"{"brief":null}"#),
        ] {
            db.add_user(-44, 1, uid, None).await.unwrap();
            db.insert_result(uid, kind, season, "", score, json)
                .await
                .unwrap();
        }
        let telegram = db.get_latest_results(-44, kind, season).await.unwrap();
        let web = db.web_leaderboard(-44, kind).await.unwrap();
        assert_eq!(telegram.len(), 2);
        assert_eq!(web.len(), 2);
        for (i, (uid, score)) in [("111111", 32_000), ("222222", 0)].into_iter().enumerate() {
            assert_eq!(telegram[i].uid, uid);
            assert_eq!(telegram[i].total_score, score);
            assert!(matches!(
                telegram[i].details,
                LeaderboardDetails::Shiyu { rating: None }
            ));
            assert_eq!(web[i].uid, uid);
            assert_eq!(web[i].total_score, i64::from(score));
        }
    }

    #[tokio::test]
    async fn public_and_telegram_rankings_share_the_season_and_scores() {
        let db = Db::new_test().await.unwrap();
        let chat = -44;
        let da = "deadly_assault";
        let shiyu = "shiyu_defense";
        let previous = "2026-11-06 04:00:00";
        let current = "2026-11-20 04:00:00";
        for uid in ["111111", "222222", "333333"] {
            db.add_user(chat, 10, uid, None).await.unwrap();
        }
        db.add_user(-55, 11, "444444", None).await.unwrap();
        for (uid, season, normal, hard) in [
            ("111111", current, 50_000, 0),
            ("111111", current, 60_000, 20_000),
            ("222222", current, 70_000, 0),
            ("333333", previous, 90_000, 0),
            ("444444", "2026-12-04 04:00:00", 99_000, 0),
        ] {
            let json = serde_json::json!({"total_score":normal, "total_star":9,
                "hard_list":[{"score":hard, "star":1}]});
            db.insert_result(uid, da, season, "end", normal, &json.to_string())
                .await
                .unwrap();
            db.insert_result(
                uid,
                shiyu,
                season,
                "end",
                normal,
                r#"{"brief":{"rating":"S"}}"#,
            )
            .await
            .unwrap();
        }
        for (kind, expected) in [
            (da, [("111111", 80_000), ("222222", 70_000)]),
            (shiyu, [("222222", 70_000), ("111111", 60_000)]),
        ] {
            let (season, entries) = db.latest_leaderboard(chat, kind).await.unwrap().unwrap();
            assert_eq!(season, current);
            let public = db.web_leaderboard(chat, kind).await.unwrap();
            assert_eq!(entries.len(), expected.len());
            assert_eq!(public.len(), expected.len());
            for ((entry, row), (uid, score)) in entries.iter().zip(public).zip(expected) {
                assert_eq!((entry.uid.as_str(), entry.total_score), (uid, score));
                assert_eq!((row.uid.as_str(), row.total_score), (uid, i64::from(score)));
                assert_eq!(row.season_start, current);
            }
            let final_board = db.get_latest_results(chat, kind, previous).await.unwrap();
            assert_eq!(final_board.len(), 1);
            assert_eq!(final_board[0].uid, "333333");
        }
    }

    #[tokio::test]
    async fn promo_baseline_follows_chat_registration_and_supports_an_empty_first_poll() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("promos.db").display());
        let db = Db::connect(&url).await.unwrap();
        db.add_user(10, 1, "111", None).await.unwrap();
        assert!(
            db.pending_promo_announcements(&[])
                .await
                .unwrap()
                .is_empty()
        );
        db.add_user(10, 2, "222", None).await.unwrap();
        db.add_user(20, 3, "333", None).await.unwrap();
        let pending = db.pending_promo_announcements(&["A"]).await.unwrap();
        assert_eq!(pending["A"], [10]); // The new chat starts with A in its baseline.
        db.mark_promo_announced(10, "A").await.unwrap();
        drop(db);
        let db = Db::connect(&url).await.unwrap();
        assert!(
            db.pending_promo_announcements(&["a"])
                .await
                .unwrap()
                .is_empty()
        );
        db.remove_user(10, "111").await.unwrap();
        assert_eq!(
            db.pending_promo_announcements(&["B"]).await.unwrap()["B"],
            [10, 20]
        );
        db.remove_user(10, "222").await.unwrap();
        assert_eq!(
            db.pending_promo_announcements(&["B"]).await.unwrap()["B"],
            [20]
        );
        db.add_user(10, 2, "222", None).await.unwrap();
        assert_eq!(
            db.pending_promo_announcements(&["B"]).await.unwrap()["B"],
            [20]
        );
    }

    #[tokio::test]
    async fn text_delivery_resumes_after_migration_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("report.db").display());
        let db = Db::connect(&url).await.unwrap();
        db.connection
            .lock()
            .await
            .execute_batch("DROP TABLE beta_pending_text; PRAGMA user_version=19;")
            .await
            .unwrap();
        db.connection
            .lock()
            .await
            .execute(
                "INSERT INTO beta_deliveries(chat_id,revision,agent) VALUES(5,\'r2\',1)",
                (),
            )
            .await
            .unwrap();
        drop(db);
        let db = Db::connect(&url).await.unwrap();
        assert!(
            db.delivered_beta_agents(5, "r2")
                .await
                .unwrap()
                .contains(&1)
        );
        let tail = vec!["вторая часть".to_string(), "третья часть".to_string()];
        db.save_pending_beta_text(5, "r2", 2, &tail).await.unwrap();
        drop(db);
        let db = Db::connect(&url).await.unwrap();
        assert_eq!(db.pending_beta_parts(5, "r2").await.unwrap()[&2], tail);
        assert!(db.pending_beta_parts(6, "r2").await.unwrap().is_empty());
        db.mark_beta_delivered(5, "r2", &[2, 3]).await.unwrap();
        assert!(db.pending_beta_parts(5, "r2").await.unwrap().is_empty());
        assert_eq!(db.delivered_beta_agents(5, "r2").await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn beta_hotfix_resumes_at_the_unconfirmed_page_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("beta.db").display());
        let db = Db::connect(&url).await.unwrap();
        db.add_user(10, 1, "1", None).await.unwrap();
        db.add_user(20, 2, "2", None).await.unwrap();
        for chat in [10, 20] {
            db.set_feature(chat, AiFeature::Diff, true).await.unwrap();
        }
        assert!(db.revision_cursors("beta", "r1").await.unwrap().is_empty());
        assert!(
            db.revision_cursors("release", "release_1")
                .await
                .unwrap()
                .is_empty()
        );
        db.mark_beta_delivered(10, "r2", &[1601, 1603])
            .await
            .unwrap();
        db.advance_revision(20, "beta", "r1", "r2").await.unwrap();
        db.save_beta_report("r1", "r2", 1601, "model", "v1", "reviewed text")
            .await
            .unwrap();
        drop(db);
        let db = Db::connect(&url).await.unwrap();
        assert_eq!(
            db.revision_cursors("beta", "r2").await.unwrap(),
            vec![(10, "r1".into())]
        );
        let delivered = db.delivered_beta_agents(10, "r2").await.unwrap();
        assert_eq!(delivered, std::collections::HashSet::from([1601, 1603]));
        assert!(db.delivered_beta_agents(20, "r2").await.unwrap().is_empty());
        assert_eq!(
            db.beta_report("r1", "r2", 1601, "model", "v1")
                .await
                .unwrap()
                .as_deref(),
            Some("reviewed text")
        );
        db.remove_user(10, "1").await.unwrap();
        db.add_user(10, 1, "3", None).await.unwrap();
        assert!(db.revision_cursors("beta", "r2").await.unwrap().is_empty());
        assert!(
            db.revision_cursors("release", "release_1")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn model_override_survives_restart_and_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("model.db").display());
        let db = Db::connect(&url).await.unwrap();
        assert_eq!(db.model_override().await.unwrap(), None);
        db.set_ai_model("gpt-6.2-sol@medium").await.unwrap();
        drop(db);
        let db = Db::connect(&url).await.unwrap();
        assert_eq!(
            db.model_override().await.unwrap().as_deref(),
            Some("gpt-6.2-sol@medium")
        );
        db.set_ai_model("gpt-6.2-sol@default").await.unwrap();
        assert_eq!(
            db.model_override().await.unwrap().as_deref(),
            Some("gpt-6.2-sol@default")
        );
        db.set_ai_model("auto").await.unwrap();
        assert_eq!(db.model_override().await.unwrap().as_deref(), Some("auto"));
    }

    #[tokio::test]
    async fn ai_cooldowns_are_atomic_global_expire_and_reset_per_user() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("limits.db").display());
        let db = Db::connect(&url).await.unwrap();
        assert_eq!(
            db.admit_ai(20, None, "Waiting", "prompt", 99, false)
                .await
                .unwrap(),
            "busy"
        );
        assert_eq!(db.ai_users(1).await.unwrap()[0].decision, "busy");
        let ask = |id| db.admit_ai(id, Some("name"), "Player", "prompt", 99, true);
        let (a, b) = tokio::join!(ask(10), ask(10));
        let mut outcomes = [a.unwrap(), b.unwrap()];
        outcomes.sort();
        assert_eq!(outcomes, ["allowed", "limited"]);
        assert_eq!(ask(20).await.unwrap(), "allowed");
        db.ban_ai(10, true).await.unwrap();
        drop(db);
        let db = Db::connect(&url).await.unwrap();
        let ask = |id| db.admit_ai(id, None, "Player", "diff", 99, true);
        db.reset_ai_limit(10).await.unwrap();
        assert_eq!(ask(10).await.unwrap(), "banned");
        db.ban_ai(10, false).await.unwrap();
        assert_eq!(ask(10).await.unwrap(), "allowed");
        assert_eq!(ask(20).await.unwrap(), "limited");
        db.connection
            .lock()
            .await
            .execute(
                "UPDATE ai_cooldowns SET until_unix=unixepoch() WHERE user_id=20",
                (),
            )
            .await
            .unwrap();
        assert_eq!(ask(20).await.unwrap(), "allowed");
        assert_eq!(ask(99).await.unwrap(), "admin");
        assert_eq!(ask(99).await.unwrap(), "admin");
        let users = db.ai_users(1).await.unwrap();
        assert_eq!(users.len(), 3);
        let user = users.iter().find(|u| u.id == 10).unwrap();
        assert_eq!(
            (user.requests, user.decision.as_str(), user.banned),
            (4, "allowed", false)
        );
    }

    #[tokio::test]
    async fn v15_migration_groups_replies_and_keeps_unrelated_sessions_separate() {
        let db = Db::new_test().await.unwrap();
        db.connection
            .lock()
            .await
            .execute_batch(
                "ALTER TABLE prompt_turns DROP COLUMN session_id;
            PRAGMA user_version=15;
            INSERT INTO prompt_turns(chat_id,topic_id,message_id,parent_id,question,answer) VALUES
                (1,5,10,NULL,'root','a'), (1,5,11,10,'reply','a'), (1,5,12,10,'sibling','a'),
                (2,5,10,NULL,'other chat','a'), (1,6,20,NULL,'other topic','a'),
                (1,5,31,30,'missing parent','a'), (1,5,32,30,'sibling','a');
            INSERT INTO prompt_parts(chat_id,message_id,first_id) VALUES(1,13,11);",
            )
            .await
            .unwrap();
        db.migrate().await.unwrap();
        let id = async |chat, topic, message| {
            db.prompt_session(chat, Some(topic), message, None)
                .await
                .unwrap()
                .unwrap()
                .id
        };
        let root = id(1, 5, 10).await;
        assert_eq!(root.get_version_num(), 4);
        assert_eq!(root, id(1, 5, 12).await);
        assert_eq!(root, id(1, 5, 13).await);
        assert_ne!(root, id(2, 5, 10).await);
        assert_ne!(root, id(1, 6, 20).await);
        assert_ne!(root, id(1, 5, 31).await);
        assert_eq!(id(1, 5, 31).await, id(1, 5, 32).await);
    }

    #[tokio::test]
    async fn v14_text_sessions_accept_image_replies_after_migration() {
        let db = Db::new_test().await.unwrap();
        db.connection.lock().await.execute_batch("ALTER TABLE prompt_turns DROP COLUMN session_id; ALTER TABLE prompt_turns DROP COLUMN image_ids;
            PRAGMA user_version=14;
            INSERT INTO prompt_turns(chat_id,message_id,question,answer) VALUES(1,1,'before','answer');").await.unwrap();
        db.migrate().await.unwrap();
        let root = db.prompt_session(1, None, 1, None).await.unwrap().unwrap();
        db.save_prompt_turn(
            1,
            None,
            2,
            Some(1),
            &DeliveredTurn {
                question: "after",
                session_id: root.id,
                answer: "new",
                image_ids: &["file".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let history = db.prompt_session(1, None, 2, None).await.unwrap().unwrap();
        assert!(history.turns[0].images.is_empty());
        assert_eq!(history.id, root.id);
        assert_eq!(history.turns[1].images, ["file"]);
    }

    #[tokio::test]
    async fn prompt_replies_recover_the_selected_branch_across_restart_and_expire_each_turn() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("prompts.db").display());
        let topic = Some(7);
        let db = Db::connect(&url).await.unwrap();
        let session_id = PromptSession::default().id;
        assert_ne!(session_id, PromptSession::default().id);
        db.save_prompt_turn(
            -1,
            topic,
            100,
            None,
            &DeliveredTurn {
                question: "Q1",
                session_id,
                answer: "A1",
                ..Default::default()
            },
        )
        .await
        .unwrap();
        db.save_prompt_part(-1, 100, 101).await.unwrap();
        db.save_prompt_turn(
            -1,
            topic,
            105,
            Some(100),
            &DeliveredTurn {
                question: "Q2",
                session_id,
                answer: "A2",
                ..Default::default()
            },
        )
        .await
        .unwrap();
        db.save_prompt_turn(
            -1,
            topic,
            106,
            Some(100),
            &DeliveredTurn {
                question: "Q3",
                session_id,
                answer: "A3",
                ..Default::default()
            },
        )
        .await
        .unwrap();
        db.save_prompt_part(-1, 106, 107).await.unwrap();
        drop(db);
        let db = Db::connect(&url).await.unwrap();
        for (id, expected) in [
            (101, vec![("Q1", "A1")]),
            (105, vec![("Q1", "A1"), ("Q2", "A2")]),
            (107, vec![("Q1", "A1"), ("Q3", "A3")]),
        ] {
            let session = db
                .prompt_session(-1, topic, id, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(session.id, session_id);
            assert_eq!(
                session
                    .turns
                    .iter()
                    .map(|t| (t.question.as_str(), t.answer.as_str()))
                    .collect::<Vec<_>>(),
                expected
            );
        }
        assert_eq!(
            db.prompt_session(-1, topic, 107, None)
                .await
                .unwrap()
                .unwrap()
                .last_answer,
            Some(106)
        );
        assert!(
            db.prompt_session(-2, topic, 101, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.prompt_session(-1, None, 101, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.prompt_session(-1, Some(8), 101, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.prompt_session(-1, topic, 999, None)
                .await
                .unwrap()
                .is_none()
        );
        db.connection
            .lock()
            .await
            .execute(
                "UPDATE prompt_turns SET expires_at=unixepoch() WHERE message_id=100",
                (),
            )
            .await
            .unwrap();
        assert!(
            db.prompt_session(-1, topic, 101, None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.prompt_session(-1, topic, 105, None)
                .await
                .unwrap()
                .unwrap()
                .turns
                .len(),
            1
        );
        db.expire_prompt_sessions().await.unwrap();
        assert_eq!(
            db.prompt_session(-1, topic, 107, None)
                .await
                .unwrap()
                .unwrap()
                .id,
            session_id
        );
        assert!(
            db.optional_string("SELECT question FROM prompt_turns WHERE message_id=100", ())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.optional_string(
                "SELECT CAST(first_id AS TEXT) FROM prompt_parts WHERE message_id=101",
                ()
            )
            .await
            .unwrap()
            .is_none()
        );
    }

    #[tokio::test]
    async fn branch_remembers_exact_season_and_attributes_constraints_to_the_speaker() {
        let db = Db::new_test().await.unwrap();
        let save = |season| rustverse_ai::TurnReferences {
            seasons: [rustverse_ai::SeasonReference {
                mode: "shiyu_defense".into(),
                season_id: season,
                version: Some("beta_1.0.0_2".into()),
                requested: "next".into(),
                page: 0,
                path: None,
            }]
            .into(),
            ..Default::default()
        };
        db.save_prompt_turn(
            -1,
            Some(8),
            100,
            None,
            &DeliveredTurn {
                question: "Нет Кафки",
                answer: "Комната 2",
                author: Some(21),
                references: save(62053),
                session_id: Uuid::new_v4(),
                image_ids: &["first".into(), "second".into()],
            },
        )
        .await
        .unwrap();
        db.save_prompt_turn(
            -1,
            Some(8),
            101,
            Some(100),
            &DeliveredTurn {
                question: "А сейчас?",
                answer: "Новый сезон",
                author: Some(22),
                references: save(62054),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        db.save_prompt_turn(
            -1,
            Some(8),
            102,
            Some(100),
            &DeliveredTurn {
                question: "А в первой?",
                answer: "Тот же сезон",
                author: Some(21),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let branch = db
            .prompt_session(-1, Some(8), 102, Some(22))
            .await
            .unwrap()
            .unwrap();
        assert!(branch.turns[0].question.starts_with("[Другой участник]"));
        assert!(branch.turns[0].answer.contains("62053"));
        assert_eq!(branch.turns[0].images, ["first", "second"]);
        assert!(branch.turns[1].images.is_empty());
        assert!(branch.turns.iter().all(|t| !t.answer.contains("62054")));
        let other = db
            .prompt_session(-1, Some(8), 101, Some(22))
            .await
            .unwrap()
            .unwrap();
        assert!(other.turns[1].question.starts_with("[Текущий участник]"));
        assert!(other.turns[1].answer.contains("62054"));
    }

    #[tokio::test]
    async fn beta_report_cache_migrates_and_isolates_prompt_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("previous-schema.db");
        {
            let database = Builder::new_local(&path).build().await.unwrap();
            database.connect().unwrap().execute_batch(
                "CREATE TABLE users(chat_id INTEGER);
                 INSERT INTO users VALUES(77);
                 CREATE TABLE beta_cursors(chat_id INTEGER PRIMARY KEY,revision TEXT NOT NULL);
                 INSERT INTO beta_cursors VALUES(77,'old_beta');
                 CREATE TRIGGER reset_beta_cursor AFTER DELETE ON users BEGIN DELETE FROM beta_cursors WHERE chat_id=OLD.chat_id; END;
                 CREATE TABLE beta_reports(previous TEXT, current TEXT, agent INTEGER, report TEXT,
                     PRIMARY KEY(previous,current,agent));
                 INSERT INTO beta_reports VALUES('before','after',42,'unversioned');
                 PRAGMA user_version=7;"
            ).await.unwrap();
        }
        let db = Db::connect(&format!("file:{}", path.display()))
            .await
            .unwrap();
        assert_eq!(
            db.revision_cursors("beta", "new").await.unwrap(),
            vec![(77, "old_beta".into())]
        );
        assert!(
            db.revision_cursors("release", "first")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            db.beta_report("before", "after", 42, "sol", "v1")
                .await
                .unwrap()
                .is_none()
        );
        for (model, version, report) in [
            ("sol", "v1", "first"),
            ("sol", "v2", "second"),
            ("other", "v2", "third"),
        ] {
            db.save_beta_report("before", "after", 42, model, version, report)
                .await
                .unwrap();
        }
        for (model, version, report) in [
            ("", "", "unversioned"),
            ("sol", "v1", "first"),
            ("sol", "v2", "second"),
            ("other", "v2", "third"),
        ] {
            assert_eq!(
                db.beta_report("before", "after", 42, model, version)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(report)
            );
        }
        assert!(
            db.beta_report("after", "before", 42, "sol", "v2")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.beta_report("before", "after", 43, "sol", "v2")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn checkpoints_are_per_chat_and_retention_is_validated() {
        let db = Db::new_test().await.unwrap();
        db.mark_checkpoint_posted(10, "deadly_assault", "season", "6h")
            .await
            .unwrap();
        assert!(
            db.is_checkpoint_posted(10, "deadly_assault", "season", "6h")
                .await
                .unwrap()
        );
        assert!(
            !db.is_checkpoint_posted(20, "deadly_assault", "season", "6h")
                .await
                .unwrap()
        );
        assert!(db.cleanup_old_results(0).await.is_err());

        db.mark_season_announcement_posted(10, "deadly_assault", "69041", "2026-07-25 06:00:00")
            .await
            .unwrap();
        assert!(
            db.is_season_announcement_posted(10, "deadly_assault", "69041")
                .await
                .unwrap()
        );
        assert!(
            !db.is_season_announcement_posted(20, "deadly_assault", "69041")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn cyrillic_nickname_lookup_is_case_insensitive_and_cookie_rotation_purges_old_secrets() {
        let db = Db::new_test().await.unwrap();
        db.add_user(-10, 1, "150000001", Some("Велина"))
            .await
            .unwrap();
        db.add_user(-20, 2, "150000002", Some("Велина"))
            .await
            .unwrap();
        assert_eq!(
            db.find_uid_by_nickname(-10, "велина")
                .await
                .unwrap()
                .as_deref(),
            Some("150000001")
        );
        assert_eq!(
            db.find_uid_by_nickname(-10, "ВЕЛИНА")
                .await
                .unwrap()
                .as_deref(),
            Some("150000001")
        );
        assert!(
            db.find_uid_by_nickname(-30, "велина")
                .await
                .unwrap()
                .is_none()
        );

        db.set_cookie("old-cookie").await.unwrap();
        db.set_cookie("new-cookie").await.unwrap();
        assert_eq!(
            db.get_cookie().await.unwrap().as_deref(),
            Some("new-cookie")
        );
        let count: i64 = db
            .connection
            .lock()
            .await
            .query("SELECT COUNT(*) FROM cookies", ())
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn drifting_rank_percent_updates_in_place_without_duplicating_history() {
        let db = Db::new_test().await.unwrap();
        let uid = "150000001";
        for (percent, hard_percent) in [(110, 210), (145, 250), (190, 280)] {
            let json = serde_json::json!({
                "total_score": 85000,
                "rank_percent": percent,
                "hard_rank_percent": hard_percent,
                "list": [{"score": 85000}]
            })
            .to_string();
            db.insert_result(
                uid,
                "deadly_assault",
                "2026-12-01",
                "2026-12-15",
                85000,
                &json,
            )
            .await
            .unwrap();
        }
        assert_eq!(
            db.web_history(uid, Some("deadly_assault"), 10)
                .await
                .unwrap()
                .len(),
            1
        );
        let latest = db
            .find_latest_result(uid, "deadly_assault", |row| {
                serde_json::from_str::<serde_json::Value>(&row.data_json).ok()
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest["rank_percent"], 190);

        for percent in [320, 415] {
            let json = serde_json::json!({
                "brief": {"score": 50000, "rank_percent": percent, "rating": "S+"},
                "fifth_layer_detail": {"rating": "S"}
            })
            .to_string();
            db.insert_result(
                uid,
                "shiyu_defense",
                "2026-12-01",
                "2026-12-15",
                50000,
                &json,
            )
            .await
            .unwrap();
        }
        assert_eq!(
            db.web_history(uid, Some("shiyu_defense"), 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn purge_and_migrate_chat_clean_up_scheduled_subscriptions() {
        let db = Db::new_test().await.unwrap();
        db.add_user(-100, 1, "150000001", Some("Player"))
            .await
            .unwrap();
        db.set_feature(-100, AiFeature::Diff, true).await.unwrap();
        db.migrate_chat(-100, -1000200).await.unwrap();
        assert!(db.get_user(-100, "150000001").await.unwrap().is_none());
        assert!(db.get_user(-1000200, "150000001").await.unwrap().is_some());
        assert!(db.feature_enabled(-1000200, AiFeature::Diff).await.unwrap());

        db.purge_unreachable_chat(-1000200).await.unwrap();
        assert!(db.get_user(-1000200, "150000001").await.unwrap().is_none());
        assert!(!db.feature_enabled(-1000200, AiFeature::Diff).await.unwrap());
    }
}
