use super::Db;
use anyhow::{Context, bail};
use libsql::params;
use uuid::Uuid;

pub(super) const SCHEMA_VERSION: i64 = 22;

impl Db {
    pub(super) async fn migrate(&self) -> anyhow::Result<()> {
        let conn = self.connection.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await
            .context("starting migration")?;
        let mut rows = tx.query("PRAGMA user_version", ()).await?;
        let version = rows.next().await?.map_or(Ok(0), |row| row.get(0))?;
        drop(rows);
        if version > SCHEMA_VERSION {
            bail!(
                "database schema version {version} is newer than supported version {SCHEMA_VERSION}"
            );
        }
        if version < 1 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS users (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL,
                    telegram_user_id INTEGER NOT NULL, uid TEXT NOT NULL, nickname TEXT,
                    registered_at TEXT NOT NULL DEFAULT (datetime('now')), UNIQUE(chat_id, uid));
                 CREATE TABLE IF NOT EXISTS cookies (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, cookie_string TEXT NOT NULL,
                    updated_at TEXT NOT NULL DEFAULT (datetime('now')));
                 CREATE TABLE IF NOT EXISTS endgame_results (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, uid TEXT NOT NULL,
                    endgame_type TEXT NOT NULL, season_start TEXT NOT NULL,
                    season_end TEXT NOT NULL, total_score INTEGER NOT NULL DEFAULT 0,
                    data_json TEXT NOT NULL, fetched_at TEXT NOT NULL DEFAULT (datetime('now')));
                 CREATE INDEX IF NOT EXISTS idx_results_uid_type
                    ON endgame_results(uid, endgame_type, season_start);
                 CREATE TABLE IF NOT EXISTS avatar_cache (
                    uid TEXT NOT NULL, avatar_id INTEGER NOT NULL, name TEXT NOT NULL,
                    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                    PRIMARY KEY (uid, avatar_id));
                 PRAGMA user_version = 1;",
            )
            .await
            .context("applying migration 1")?;
        }
        if version < 2 {
            let mut rows = tx
                .query(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master
                     WHERE type='table' AND name='checkpoints_posted')",
                    (),
                )
                .await?;
            let legacy: i64 = rows
                .next()
                .await?
                .context("legacy checkpoint existence query returned no row")?
                .get(0)?;
            drop(rows);
            if legacy != 0 {
                tx.execute_batch(
                    "ALTER TABLE checkpoints_posted RENAME TO checkpoints_posted_legacy;
                     CREATE TABLE checkpoints_posted (
                       id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL,
                       endgame_type TEXT NOT NULL, season_start TEXT NOT NULL,
                       checkpoint TEXT NOT NULL, posted_at TEXT NOT NULL DEFAULT (datetime('now')),
                       UNIQUE(chat_id,endgame_type,season_start,checkpoint));
                     INSERT OR IGNORE INTO checkpoints_posted
                       (chat_id,endgame_type,season_start,checkpoint,posted_at)
                     SELECT chats.chat_id,old.endgame_type,old.season_start,old.checkpoint,old.posted_at
                     FROM checkpoints_posted_legacy old
                     CROSS JOIN (SELECT DISTINCT chat_id FROM users) chats;
                     DROP TABLE checkpoints_posted_legacy;",
                )
                .await?;
            } else {
                tx.execute_batch(
                    "CREATE TABLE checkpoints_posted (
                       id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL,
                       endgame_type TEXT NOT NULL, season_start TEXT NOT NULL,
                       checkpoint TEXT NOT NULL, posted_at TEXT NOT NULL DEFAULT (datetime('now')),
                       UNIQUE(chat_id,endgame_type,season_start,checkpoint));",
                )
                .await?;
            }
            tx.execute("PRAGMA user_version = 2", ()).await?;
        }
        // v3 deduplicated the entire season before creating an index retired
        // in v21. Skip that step on direct upgrades to preserve A → B → A.
        if version < 4 {
            tx.execute_batch(
                "CREATE TABLE season_announcements (
                    chat_id INTEGER NOT NULL,
                    event_kind TEXT NOT NULL,
                    season_id TEXT NOT NULL,
                    starts_at TEXT NOT NULL,
                    posted_at TEXT NOT NULL DEFAULT (datetime('now')),
                    PRIMARY KEY(chat_id,event_kind,season_id));
                 PRAGMA user_version = 4;",
            )
            .await
            .context("applying migration 4")?;
        }
        if version < 5 {
            tx.execute_batch(
                "CREATE TABLE season_events (
                    endgame_type TEXT NOT NULL,
                    season_id TEXT NOT NULL,
                    starts_at TEXT NOT NULL,
                    ends_at TEXT,
                    name TEXT NOT NULL,
                    observed_at TEXT NOT NULL DEFAULT (datetime('now')),
                    PRIMARY KEY(endgame_type, season_id));
                 CREATE INDEX idx_season_events_start
                    ON season_events(endgame_type, starts_at);
                 PRAGMA user_version = 5;",
            )
            .await
            .context("applying migration 5")?;
        }
        if version < 6 {
            tx.execute_batch(
                "CREATE TABLE promo_chat_baselines (
                    chat_id INTEGER PRIMARY KEY, codes_json TEXT NOT NULL);
                 CREATE TABLE promo_announcements (
                    chat_id INTEGER NOT NULL, code TEXT COLLATE NOCASE NOT NULL,
                    posted_at TEXT NOT NULL DEFAULT (datetime('now')),
                    PRIMARY KEY(chat_id, code));
                 CREATE TRIGGER reset_promo_baseline AFTER DELETE ON users
                 WHEN NOT EXISTS (SELECT 1 FROM users WHERE chat_id = OLD.chat_id)
                 BEGIN
                    DELETE FROM promo_chat_baselines WHERE chat_id = OLD.chat_id;
                 END;
                 PRAGMA user_version = 6;",
            )
            .await
            .context("applying migration 6")?;
        }
        if version < 7 {
            tx.execute_batch(
                "CREATE TABLE beta_cursors(chat_id INTEGER PRIMARY KEY, revision TEXT NOT NULL);
                 CREATE TABLE beta_deliveries(chat_id INTEGER NOT NULL, revision TEXT NOT NULL, agent INTEGER NOT NULL,
                    PRIMARY KEY(chat_id, revision, agent));
                 CREATE TABLE beta_reports(previous TEXT NOT NULL, current TEXT NOT NULL, agent INTEGER NOT NULL,
                    report TEXT NOT NULL, PRIMARY KEY(previous,current,agent));
                 CREATE TRIGGER reset_beta_cursor AFTER DELETE ON users
                   WHEN NOT EXISTS (SELECT 1 FROM users WHERE chat_id=OLD.chat_id)
                   BEGIN DELETE FROM beta_cursors WHERE chat_id=OLD.chat_id; END;
                 PRAGMA user_version = 7;"
            ).await.context("applying migration 7")?;
        }
        if version < 8 {
            // Old rows do not identify the model or prompts used to generate them.
            tx.execute_batch(
                "ALTER TABLE beta_reports RENAME TO beta_reports_v7;
                 CREATE TABLE beta_reports(previous TEXT NOT NULL, current TEXT NOT NULL, agent INTEGER NOT NULL,
                    model TEXT NOT NULL, prompt_version TEXT NOT NULL, report TEXT NOT NULL,
                    PRIMARY KEY(previous,current,agent,model,prompt_version));
                 INSERT INTO beta_reports SELECT previous,current,agent,'','',report FROM beta_reports_v7;
                 DROP TABLE beta_reports_v7;
                 PRAGMA user_version = 8;"
            ).await.context("applying migration 8")?;
        }
        if version < 9 {
            tx.execute_batch(
                "DROP TRIGGER reset_beta_cursor;
                 CREATE TABLE revision_cursors(chat_id INTEGER NOT NULL, branch TEXT NOT NULL,
                    revision TEXT NOT NULL, PRIMARY KEY(chat_id,branch));
                 INSERT INTO revision_cursors SELECT chat_id,'beta',revision FROM beta_cursors;
                 DROP TABLE beta_cursors;
                 CREATE TRIGGER reset_revision_cursor AFTER DELETE ON users
                   WHEN NOT EXISTS (SELECT 1 FROM users WHERE chat_id=OLD.chat_id)
                   BEGIN DELETE FROM revision_cursors WHERE chat_id=OLD.chat_id; END;
                 CREATE TABLE ai_cooldowns(user_id INTEGER PRIMARY KEY, until_unix INTEGER NOT NULL);
                 PRAGMA user_version=9;"
            ).await.context("applying migration 9")?;
        }
        if version < 10 {
            tx.execute_batch(
                "CREATE TABLE ai_bans(user_id INTEGER PRIMARY KEY);
                 CREATE TABLE ai_requests(id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL,
                   username TEXT, full_name TEXT NOT NULL, command TEXT NOT NULL,
                   decision TEXT NOT NULL, at_unix INTEGER NOT NULL DEFAULT (unixepoch()));
                 CREATE INDEX ai_requests_user ON ai_requests(user_id,id);
                 CREATE TRIGGER start_ai_cooldown AFTER INSERT ON ai_requests
                 WHEN NEW.decision='allowed' BEGIN
                   INSERT INTO ai_cooldowns VALUES(NEW.user_id, NEW.at_unix+60)
                   ON CONFLICT(user_id) DO UPDATE SET until_unix=excluded.until_unix;
                 END;
                 PRAGMA user_version=10;",
            )
            .await
            .context("applying migration 10")?;
        }
        if version < 11 {
            tx.execute_batch(
                "CREATE TABLE prompt_turns (
                    chat_id INTEGER NOT NULL, message_id INTEGER NOT NULL, topic_id INTEGER,
                    parent_id INTEGER, question TEXT NOT NULL, answer TEXT NOT NULL,
                    expires_at INTEGER NOT NULL DEFAULT (unixepoch()+86400),
                    PRIMARY KEY(chat_id,message_id));
                 CREATE INDEX prompt_turns_expiry ON prompt_turns(expires_at);
                 CREATE TABLE prompt_parts (
                    chat_id INTEGER NOT NULL, message_id INTEGER NOT NULL, first_id INTEGER NOT NULL,
                    PRIMARY KEY(chat_id,message_id));
                 CREATE INDEX prompt_parts_first ON prompt_parts(chat_id,first_id);
                 CREATE TRIGGER expire_prompt_parts AFTER DELETE ON prompt_turns BEGIN
                    DELETE FROM prompt_parts WHERE chat_id=OLD.chat_id AND first_id=OLD.message_id;
                 END;
                 PRAGMA user_version=11;",
            ).await.context("applying migration 11")?;
        }
        if version < 12 {
            tx.execute_batch(
                "CREATE TABLE ai_model (
                id INTEGER PRIMARY KEY CHECK(id=1), setting TEXT NOT NULL);
                PRAGMA user_version=12;",
            )
            .await
            .context("applying migration 12")?;
        }
        if version < 13 {
            tx.execute_batch(
                "ALTER TABLE prompt_turns ADD COLUMN author INTEGER;
                ALTER TABLE prompt_turns ADD COLUMN lookup_refs TEXT;
                PRAGMA user_version=13;",
            )
            .await
            .context("applying migration 13")?;
        }
        if version < 14 {
            tx.execute_batch(
                "CREATE TABLE chat_features (
                    chat_id INTEGER PRIMARY KEY, prompt INTEGER NOT NULL DEFAULT 0,
                    diff INTEGER NOT NULL DEFAULT 0, title TEXT);
                 INSERT INTO chat_features(chat_id,prompt,diff) SELECT DISTINCT chat_id,1,1 FROM users;
                 CREATE INDEX prompt_turns_parent ON prompt_turns(chat_id,parent_id);
                 CREATE TRIGGER disable_chat_diff AFTER UPDATE OF diff ON chat_features
                 WHEN OLD.diff=1 AND NEW.diff=0 BEGIN
                    DELETE FROM revision_cursors WHERE chat_id=NEW.chat_id;
                 END;
                 PRAGMA user_version=14;",
            ).await.context("applying migration 14")?;
        }
        if version < 15 {
            tx.execute_batch(
                "ALTER TABLE prompt_turns ADD COLUMN image_ids TEXT NOT NULL DEFAULT '[]';
                PRAGMA user_version=15;",
            )
            .await
            .context("applying migration 15")?;
        }
        if version < 16 {
            tx.execute_batch("ALTER TABLE prompt_turns ADD COLUMN session_id TEXT;")
                .await?;
            // Backfill each surviving conversation in one transaction, including
            // branches whose original parent has already expired and been deleted.
            let mut roots = tx
                .query(
                    "SELECT DISTINCT t.chat_id,t.topic_id,COALESCE(t.parent_id,t.message_id) FROM prompt_turns t
                WHERE NOT EXISTS (SELECT 1 FROM prompt_turns p WHERE p.chat_id=t.chat_id
                    AND p.topic_id IS t.topic_id AND p.message_id=t.parent_id)",
                    (),
                )
                .await?;
            let mut root_rows = Vec::new();
            while let Some(root) = roots.next().await? {
                root_rows.push((
                    root.get::<i64>(0)?,
                    root.get::<Option<i32>>(1)?,
                    root.get::<i32>(2)?,
                ));
            }
            drop(roots);
            for (chat_id, topic_id, root_id) in root_rows {
                tx.execute("WITH RECURSIVE branch(id) AS (SELECT ?3 UNION ALL
                    SELECT p.message_id FROM prompt_turns p JOIN branch ON p.parent_id=branch.id
                    WHERE p.chat_id=?1 AND p.topic_id IS ?2)
                    UPDATE prompt_turns SET session_id=?4 WHERE chat_id=?1 AND topic_id IS ?2 AND message_id IN branch",
                    params![chat_id, topic_id, root_id, Uuid::new_v4().to_string()]).await?;
            }
            tx.execute_batch("PRAGMA user_version=16;").await?;
        }
        if version < 19 {
            // Versions 17 and 18 indexed battle rosters for the retired AI tools.
            tx.execute_batch(
                "DROP TRIGGER IF EXISTS collect_played_agents;
                 DROP TRIGGER IF EXISTS cache_used_agent;
                 DROP VIEW IF EXISTS played_agents;
                 DROP TABLE IF EXISTS used_agents;
                 PRAGMA user_version=19;",
            )
            .await
            .context("retiring the AI roster index")?;
        }
        if version < 20 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS beta_pending_text (
                    chat_id INTEGER NOT NULL, revision TEXT NOT NULL, agent INTEGER NOT NULL,
                    remaining TEXT NOT NULL, PRIMARY KEY(chat_id,revision,agent));
                 PRAGMA user_version=20;",
            )
            .await
            .context("applying migration 20")?;
        }
        if version < 21 {
            tx.execute_batch(
                "DROP INDEX IF EXISTS idx_results_snapshot_unique;
                 PRAGMA user_version=21;",
            )
            .await
            .context("applying migration 21")?;
        }
        if version < 22 {
            let mut rows = tx
                .query(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master
                     WHERE type='table' AND name='endgame_results')",
                    (),
                )
                .await?;
            let has_results: i64 = rows.next().await?.map_or(Ok(0), |row| row.get(0))?;
            drop(rows);
            if has_results != 0 {
                tx.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_results_fetched_at
                        ON endgame_results(fetched_at);
                     CREATE INDEX IF NOT EXISTS idx_results_uid_id
                        ON endgame_results(uid, id DESC);
                     CREATE INDEX IF NOT EXISTS idx_results_uid_type_id
                        ON endgame_results(uid, endgame_type, id DESC);",
                )
                .await
                .context("indexing endgame_results in migration 22")?;
            }
            tx.execute_batch("PRAGMA user_version=22;")
                .await
                .context("applying migration 22")?;
        }
        tx.commit().await.context("committing migrations")?;
        Ok(())
    }
}
