const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const { runInNewContext } = require("node:vm");

const script = readFileSync(join(__dirname, "app.js"), "utf8");

async function openPage(search, groups = [-55, -44]) {
  const requests = [];
  const elements = {
    chat: { value: "", add(option) { if (!this.value && !option.disabled) this.value = option.value; } },
    type: { value: "deadly_assault" },
    uid: {}, summary: {}, "history-form": {},
    rows: { replaceChildren() {} }, chart: { replaceChildren() {} },
  };
  const location = new URL("https://example.invalid/players" + search);
  await runInNewContext(script, {
    location, URLSearchParams,
    history: { replaceState(_, title, url) { location.href = new URL(url, location).href; } },
    document: { getElementById: id => elements[id], createElement: () => ({}) },
    Option: class { constructor(label, value) { this.value = String(value); } },
    fetch: async path => {
      requests.push(path);
      const data = path === "/api/chats" ? groups.map(chat_id => ({ chat_id, user_count: 1 })) : [];
      return { ok: true, json: async () => data };
    },
  });
  return { requests, elements, params: location.searchParams };
}

test("private and stale history links wait for an explicit group selection", async () => {
  for (const suffix of ["", "&chat=22222222", "&chat=-999"]) {
    const { requests, elements, params } = await openPage("?uid=150000001&kind=shiyu_defense" + suffix);
    assert.deepEqual(requests, ["/api/chats", "/api/users/150000001/history?kind=shiyu_defense"]);
    assert.equal(params.has("chat"), false);
    assert.equal(params.get("uid"), "150000001");
    elements.type.value = "deadly_assault";
    elements.type.onchange();
    assert.equal(requests.at(-1), "/api/users/150000001/history?kind=deadly_assault");
    assert.equal(requests.some(path => path.includes("/leaderboard/")), false);
    elements.chat.value = "-44";
    elements.chat.onchange();
    assert.equal(requests.at(-1), "/api/chats/-44/leaderboard/deadly_assault");
  }
});

test("group links select their group and the players page defaults to the first group", async () => {
  const group = await openPage("?uid=150000001&chat=-44&kind=shiyu_defense");
  assert.equal(group.params.get("chat"), "-44");
  assert.equal(group.requests[1], "/api/chats/-44/leaderboard/shiyu_defense");
  const index = await openPage("");
  assert.equal(index.requests[1], "/api/chats/-55/leaderboard/deadly_assault");
  const empty = await openPage("?uid=150000001", []);
  assert.deepEqual(empty.requests, ["/api/chats", "/api/users/150000001/history?kind=deadly_assault"]);
});
