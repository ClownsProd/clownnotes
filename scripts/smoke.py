#!/usr/bin/env python3
"""End-to-end check of a running ClownNotes server over REST and MCP.

Usage: smoke.py BASE_URL ADMIN_USER ADMIN_PASSWORD
Creates its own organization and users, so it is safe to run repeatedly.
"""
import io
import json
import sys
import urllib.error
import urllib.request
import uuid
import zipfile

base, admin_user, admin_password = sys.argv[1].rstrip("/"), sys.argv[2], sys.argv[3]
failures = []


def call(method, path, body=None, token=None, expect=200):
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(base + path, data=data, method=method)
    if data is not None:
        request.add_header("Content-Type", "application/json")
    if token:
        request.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(request) as response:
            status, raw = response.status, response.read()
    except urllib.error.HTTPError as error:
        status, raw = error.code, error.read()
    if status != expect:
        raise AssertionError(f"{method} {path}: expected {expect}, got {status}: {raw[:300]!r}")
    return json.loads(raw) if raw else None


def upload(path, data, token, expect=200):
    request = urllib.request.Request(base + path, data=data, method="POST")
    request.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(request) as response:
            status, raw = response.status, response.read()
    except urllib.error.HTTPError as error:
        status, raw = error.code, error.read()
    if status != expect:
        raise AssertionError(f"POST {path}: expected {expect}, got {status}: {raw[:300]!r}")
    return json.loads(raw) if raw else None


def check(name, condition, detail=""):
    print(("ok   " if condition else "FAIL ") + name + (f"  {detail}" if detail and not condition else ""))
    if not condition:
        failures.append(name)


rpc_id = 0


def mcp(token, method, params=None, expect=200):
    global rpc_id
    rpc_id += 1
    return call("POST", "/mcp", {"jsonrpc": "2.0", "id": rpc_id, "method": method, "params": params or {}}, token, expect)


def tool(token, name, **arguments):
    result = mcp(token, "tools/call", {"name": name, "arguments": arguments})["result"]
    text = result["content"][0]["text"]
    return result["isError"], text


suffix = uuid.uuid4().hex[:6]
admin = call("POST", "/api/auth/login", {"username": admin_user, "password": admin_password})["token"]
call("POST", "/api/auth/login", {"username": admin_user, "password": "definitely wrong"}, expect=400)
call("GET", "/api/me", expect=401)

# Accounts and organizations: only the administrator creates them.
org = call("POST", "/api/admin/orgs", {"name": f"Smoke {suffix}"}, admin)
other_org = call("POST", "/api/admin/orgs", {"name": f"Other {suffix}"}, admin)
member = call("POST", "/api/admin/users", {"username": f"member-{suffix}", "password": "member-pass-1"}, admin)
outsider = call("POST", "/api/admin/users", {"username": f"outsider-{suffix}", "password": "outsider-pass-1"}, admin)
call("POST", f"/api/admin/orgs/{org['id']}/members", {"user_id": member["id"]}, admin)
user = call("POST", "/api/auth/login", {"username": member["username"], "password": "member-pass-1"})["token"]
stranger = call("POST", "/api/auth/login", {"username": outsider["username"], "password": "outsider-pass-1"})["token"]
call("POST", "/api/admin/orgs", {"name": "nope"}, user, expect=403)
call("GET", "/api/admin/users", token=user, expect=403)
me = call("GET", "/api/me", token=user)
check("member sees only their organization", [o["id"] for o in me["orgs"]] == [org["id"]])
call("GET", f"/api/orgs/{org['id']}/pages", token=stranger, expect=403)

# The page tree.
pages_url = f"/api/orgs/{org['id']}/pages"
project = call("POST", pages_url, {"title": "Project"}, user)
spec = call("POST", pages_url, {"title": "Spec", "parent_id": project["id"], "markdown": "Built on [[Roadmap]] and [[Ghost]]."}, user)
roadmap = call("POST", pages_url, {"title": "Roadmap", "parent_id": project["id"]}, user)
notes = call("POST", pages_url, {"title": "Notes"}, user)
call("GET", f"/api/pages/{spec['id']}", token=stranger, expect=403)
call("POST", f"/api/pages/{project['id']}/move", {"parent_id": spec["id"], "append": True}, user, expect=400)
call("POST", f"/api/pages/{notes['id']}/move", {"parent_id": spec["id"], "append": True}, user)
detail = call("GET", f"/api/pages/{notes['id']}", token=user)
check("moved page has the full ancestor chain", [a["title"] for a in detail["relations"]["ancestors"]] == ["Project", "Spec"])
tree = call("GET", pages_url, token=user)
check("tree lists every page", len(tree) == 4)

# Links and backlinks.
detail = call("GET", f"/api/pages/{spec['id']}", token=user)
out = detail["relations"]["outgoing"]
check("wikilink resolves to the page", any(r["page"] and r["page"]["id"] == roadmap["id"] for r in out))
check("missing link target is reported", any(r["page"] is None and r["target_title"] == "Ghost" for r in out))
back = call("GET", f"/api/pages/{roadmap['id']}/relations", token=user)["incoming"]
check("backlink is found", [r["page"]["title"] for r in back] == ["Spec"])
call("PATCH", f"/api/pages/{roadmap['id']}", {"title": "Roadmap 2027"}, user)
detail = call("GET", f"/api/pages/{spec['id']}", token=user)
check("renaming a page rewrites links to it", "[[Roadmap 2027]]" in detail["markdown"], detail["markdown"])
hits = call("GET", f"/api/orgs/{org['id']}/search?q=roadmap", token=user)
check("search finds title and body matches", {h["page"]["title"] for h in hits} == {"Roadmap 2027", "Spec"})
hits = call("GET", f"/api/orgs/{org['id']}/search?q=2027%20roadmap", token=user)
check("search finds words in any order", hits and hits[0]["page"]["title"] == "Roadmap 2027", hits)
hits = call("GET", f"/api/orgs/{org['id']}/search?q=%222027%20roadmap%22", token=user)
check("quoted words match only as written", hits == [], hits)

# Trash and restore.
call("DELETE", f"/api/pages/{spec['id']}", token=user)
check("deleting a page removes its sub-pages", len(call("GET", pages_url, token=user)) == 2)
trash = call("GET", f"/api/orgs/{org['id']}/trash", token=user)
check("trash lists the deleted root", [t["id"] for t in trash["pages"]] == [spec["id"]])
call("POST", f"/api/pages/{spec['id']}/restore", token=user)
check("restore brings the subtree back", len(call("GET", pages_url, token=user)) == 4)

# MCP with a personal API token.
api = call("POST", "/api/tokens", {"name": "smoke agent"}, user)["token"]
call("POST", "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "ping"}, expect=401)
init = mcp(api, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "0"}})["result"]
check("MCP initialize echoes the protocol version", init["protocolVersion"] == "2025-06-18" and "tools" in init["capabilities"])
call("POST", "/mcp", {"jsonrpc": "2.0", "method": "notifications/initialized"}, api, expect=202)
names = [t["name"] for t in mcp(api, "tools/list")["result"]["tools"]]
check("MCP lists its tools", "get_whiteboard" in names and "get_page_relations" in names, str(names))
error, text = tool(api, "list_orgs")
check("MCP list_orgs is scoped to the user", not error and [o["id"] for o in json.loads(text)] == [org["id"]])
error, text = tool(api, "get_page_tree", org_id=org["id"])
check("MCP outline shows the hierarchy", "- Project" in text and "\n  - Spec" in text and "\n    - Notes" in text, text)
error, _ = tool(api, "get_page_tree", org_id=other_org["id"])
check("MCP refuses another organization", error)
error, text = tool(api, "create_page", org_id=org["id"], title="Risks", parent_id=project["id"], markdown="Tracked in [[Spec]].")
risks = json.loads(text)
error, text = tool(api, "whiteboard_connect", page_id=project["id"], **{"from": spec["id"], "to": roadmap["id"]}, label="implements")
check("MCP connects two pages on a whiteboard", not error, text)
error, text = tool(api, "whiteboard_add_card", page_id=project["id"], text="Is the scope right?", scale=2)
note_id = json.loads(text)["node_id"]
error, text = tool(api, "whiteboard_connect", page_id=project["id"], **{"from": note_id, "to": risks["id"]}, label="question for")
check("MCP connects a text note to a page", not error, text)
error, text = tool(api, "whiteboard_connect", page_id=project["id"], **{"from": "nope", "to": risks["id"]})
check("MCP rejects an unknown endpoint", error)
error, text = tool(api, "get_whiteboard", page_id=project["id"])
board = json.loads(text)
check("MCP whiteboard has cards and connectors", len(board["nodes"]) == 4 and len(board["edges"]) == 2, text)
note = next((n for n in board["nodes"] if n["node_id"] == note_id), {})
check("MCP card keeps its scale", note.get("scale") == 2, str(note))
check("MCP whiteboard relations are readable", "Spec -[implements]-> Roadmap 2027" in board["relations"], str(board["relations"]))
error, text = tool(api, "get_page_relations", page_id=roadmap["id"])
incoming = json.loads(text)["relations"]["incoming"]
check(
    "MCP relations include the whiteboard connection",
    any(r["kind"] == "board_edge" and r.get("label") == "implements" and r["on_whiteboard_of"]["title"] == "Project" for r in incoming),
    text,
)
error, text = tool(api, "get_org_graph", org_id=org["id"])
graph = json.loads(text)
kinds = {e["kind"] for e in graph["edges"]}
check("MCP graph has every kind of connection", kinds == {"parent", "wikilink", "board_card", "board_edge"}, str(kinds))
error, text = tool(api, "update_page", page_id=risks["id"], append_markdown="Second line.")
error, text = tool(api, "get_page", page_id=risks["id"])
page = json.loads(text)
check("MCP append keeps the existing body", page["markdown"] == "Tracked in [[Spec]].\nSecond line." and page["path"] == ["Project"], text)
board = call("GET", f"/api/pages/{project['id']}/board", token=user)
check("REST board matches MCP edits", len(board["nodes"]) == 4 and len(board["edges"]) == 2)

# Public links: a page and its sub-pages, readable without an account.
call("GET", f"/api/pages/{spec['id']}/share", expect=401)
call("POST", f"/api/pages/{spec['id']}/share", {}, stranger, expect=403)
share = call("POST", f"/api/pages/{spec['id']}/share", {}, user)
check("sharing gives a link that covers the sub-pages", share["token"].startswith("cnl_") and share["page_count"] == 2, str(share))
shared = call("GET", f"/api/public/{share['token']}")
check("a public link lists the page and its sub-pages only", {p["title"] for p in shared["pages"]} == {"Spec", "Notes"}, str(shared))
check("a public page comes with its document", bool(call("GET", f"/api/public/{share['token']}/pages/{spec['id']}")["snapshot"]))
call("GET", f"/api/public/{share['token']}/pages/{roadmap['id']}", expect=404)
call("DELETE", f"/api/pages/{spec['id']}/share", token=user)
call("GET", f"/api/public/{share['token']}", expect=404)
# Publishing the whole organization: owners and administrators only.
check("members see whether it is published", call("GET", f"/api/orgs/{org['id']}/publish", token=user)["token"] is None)
call("POST", f"/api/orgs/{org['id']}/publish", {}, user, expect=403)
published = call("POST", f"/api/orgs/{org['id']}/publish", {}, admin)
docs = call("GET", f"/api/public/{published['token']}")
check("published documentation lists every page", docs["whole_org"] and len(docs["pages"]) >= 4 and docs["title"] == org["name"], str(docs)[:300])
call("DELETE", f"/api/orgs/{org['id']}/publish", token=admin)
call("GET", f"/api/public/{published['token']}", expect=404)
info = call("GET", "/api/info")
check("the server names itself for clients hosted elsewhere", info["name"] == "clownnotes")

# GitHub sign-in: only a server configured for it answers; made-up tickets never work.
if info.get("github"):
    call("POST", "/api/auth/github/finish", {"ticket": "made-up"}, expect=400)
    call("POST", "/api/me/github/link", {"return": "https://evil.example/"}, user, expect=400)
else:
    call("POST", "/api/auth/github/finish", {"ticket": "made-up"}, expect=404)
me = call("GET", "/api/me", token=user)
call("DELETE", "/api/me/github", token=user)
check("accounts show their GitHub link", "github_login" in me["user"] and me["user"]["github_login"] is None)

# Comments: written, answered and resolved by members; nobody else sees them.
thread = call("POST", f"/api/pages/{project['id']}/threads", {"anchor": {"on": "page"}, "body": "Is this right?"}, user)
call("POST", f"/api/threads/{thread['id']}/comments", {"body": "Yes."}, admin)
call("POST", f"/api/threads/{thread['id']}/resolve", {}, user)
threads = call("GET", f"/api/pages/{project['id']}/threads", token=user)["threads"]
check(
    "comments are answered and resolved",
    [c["body"] for c in threads[0]["comments"]] == ["Is this right?", "Yes."] and threads[0]["resolved_at"] is not None,
    str(threads),
)
call("GET", f"/api/pages/{project['id']}/threads", token=stranger, expect=403)
call("POST", f"/api/threads/{thread['id']}/comments", {"body": "Hi"}, stranger, expect=403)
call("DELETE", f"/api/comments/{thread['comments'][0]['id']}", token=stranger, expect=403)

# Mentions and the inbox: naming someone tells them, once, and only those who can open the page.
bob_id = me["user"]["id"]
call("POST", "/api/inbox/read", {"all": True}, user)
people = call("GET", f"/api/orgs/{org['id']}/people", token=user)
check("members and administrators can be named", bob_id in [p["id"] for p in people] and len(people) >= 2, str(people))
call("GET", f"/api/orgs/{org['id']}/people", token=stranger, expect=403)
stranger_id = call("GET", "/api/me", token=stranger)["user"]["id"]
line = f"Ask [@Someone](user:{bob_id}) and [@Else](user:{stranger_id})"
named = call("POST", f"/api/orgs/{org['id']}/pages", {"title": "Named", "markdown": line}, admin)
inbox = call("GET", "/api/inbox", token=user)
check("a mention in a note is in the inbox", inbox["unread"] == 1 and inbox["notices"][0]["text"] == line, str(inbox))
check("nobody hears of a page they cannot open", call("GET", "/api/inbox", token=stranger)["notices"] == [])
asked = call("POST", f"/api/pages/{named['id']}/threads", {"anchor": {"on": "page"}, "body": f"[@Someone](user:{bob_id})?"}, admin)
call("POST", f"/api/threads/{asked['id']}/comments", {"body": "Yes."}, user)
check("answering a comment marks it as read", call("GET", "/api/inbox", token=user)["unread"] == 1)
top = call("GET", "/api/inbox", token=admin)["notices"][0]
check("an answer is in the inbox", top["kind"] == "reply" and top["text"] == "Yes." and top["thread_id"] == asked["id"], str(top))
call("DELETE", f"/api/pages/{named['id']}", token=admin)
check("a deleted page leaves the inbox", call("GET", "/api/inbox", token=user)["unread"] == 0)

# Agents comment too, marked with their token's name.
people = json.loads(tool(api, "list_people", org_id=org["id"])[1])
error, text = tool(api, "add_comment", page_id=project["id"], quote="no such words", body="Hm")
check("MCP refuses to comment on words that are not there", error, text)
error, text = tool(api, "add_comment", page_id=project["id"], node_id=note_id, body=f"[@Someone](user:{people[0]['id']}) see this")
started = json.loads(text)
check("MCP comments on a card", started["about"] == {"kind": "card", "node_id": note_id} and started["comments"][0]["via_token"], text)
error, text = tool(api, "add_comment", thread_id=started["thread_id"], body="And this")
check("MCP replies in a thread", len(json.loads(text)["comments"]) == 2, text)
tool(api, "resolve_thread", thread_id=started["thread_id"])
open_threads, every_thread = (json.loads(tool(api, "list_comments", page_id=project["id"], include_resolved=r)[1]) for r in (False, True))
ids = [t["thread_id"] for t in every_thread]
check("MCP resolves threads", started["thread_id"] in ids and started["thread_id"] not in [t["thread_id"] for t in open_threads], str(every_thread))
check("MCP reads the inbox", "unread" in json.loads(tool(api, "list_inbox", include_read=True)[1]))

# Tasks: one list of what the pages say.
todo = call("POST", f"/api/orgs/{org['id']}/pages", {"title": "To do", "markdown": f"- [ ] Second due:2031-02-02\n- [ ] First [@A](user:{people[0]['id']}) due:2031-01-01\n"}, admin)
error, text = tool(api, "list_tasks", org_id=org["id"], due="2031-12-31")
tasks = json.loads(text)
check("tasks are listed by date", [t["line"] for t in tasks] == [1, 0] and tasks[0]["people"][0]["id"] == people[0]["id"], text)
error, text = tool(api, "set_task_done", page_id=todo["id"], line=1, text=tasks[0]["text"])
check("MCP ticks a task on its page", not error and "- [x] First" in json.loads(tool(api, "get_page", page_id=todo["id"])[1])["markdown"], text)
call("POST", f"/api/pages/{todo['id']}/tasks", {"line": 0, "text": "Another", "done": True}, admin, expect=400)
left = call("GET", f"/api/orgs/{org['id']}/tasks?due=2031-12-31", token=admin)
check("done tasks leave the list", [t["line"] for t in left] == [0], str(left))

# Export: a zip of markdown files, an exact copy and the files, for members.
call("POST", f"/api/orgs/{org['id']}/export-ticket", {}, stranger, expect=403)
ticket = call("POST", f"/api/orgs/{org['id']}/export-ticket", {}, user)
with urllib.request.urlopen(base + ticket["path"]) as response:
    exported = zipfile.ZipFile(io.BytesIO(response.read()))
names = exported.namelist()
check(
    "the export has markdown files and an exact copy",
    any(n.endswith("/Project.md") for n in names)
    and any(n.endswith("/Project/Spec.md") for n in names)
    and any(n.endswith("/.clownnotes/manifest.json") for n in names),
    str(names),
)
project_md = exported.read(next(n for n in names if n.endswith("/Project.md"))).decode()
check("the export writes whiteboard notes into the page", "Is the scope right?" in project_md, project_md)
call("GET", ticket["path"], expect=404)

# Import: the export comes back exactly under a page; a markdown file too.
with urllib.request.urlopen(base + call("POST", f"/api/orgs/{org['id']}/export-ticket", {}, user)["path"]) as response:
    archive = response.read()
upload(f"/api/orgs/{org['id']}/import", archive, stranger, expect=403)
holder = call("POST", pages_url, {"title": "Restored"}, user)
report = upload(f"/api/orgs/{org['id']}/import?parent={holder['id']}", archive, user)
tree_after = call("GET", pages_url, token=user)
restored = [p for p in tree_after if p.get("parent_id") == holder["id"]]
check("an export imports back under a page", report["pages"] >= 4 and {p["title"] for p in restored} >= {"Project"}, str(report))
report = upload(f"/api/orgs/{org['id']}/import?file=Field%20notes.md", b"# Field notes\n\nSeen [[Spec]].\n", user)
titles = {p["title"] for p in call("GET", pages_url, token=user)}
check("a markdown file imports as a page", report["pages"] == 1 and "Field notes" in titles, str(report))

# Clean up what this run created.
call("DELETE", f"/api/admin/orgs/{org['id']}", token=admin)
call("DELETE", f"/api/admin/orgs/{other_org['id']}", token=admin)
call("PATCH", f"/api/admin/users/{member['id']}", {"disabled": True}, admin)
call("GET", "/api/me", token=user, expect=401)
call("DELETE", f"/api/admin/users/{member['id']}", token=stranger, expect=403)
call("DELETE", f"/api/admin/users/{call('GET', '/api/me', token=admin)['user']['id']}", token=admin, expect=400)
for account in (member, outsider):
    call("DELETE", f"/api/admin/users/{account['id']}", token=admin)
call("DELETE", f"/api/admin/users/{member['id']}", token=admin, expect=404)
call("GET", "/api/me", token=stranger, expect=401)
call("POST", "/api/auth/login", {"username": outsider["username"], "password": "outsider-pass-1"}, expect=400)
left = {u["id"] for u in call("GET", "/api/admin/users", token=admin)}
check("deleted accounts are gone", not left & {member["id"], outsider["id"]})

print(f"\n{len(failures)} failed" if failures else "\nall checks passed")
sys.exit(1 if failures else 0)
