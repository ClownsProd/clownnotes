# ClownNotes

> **Note:** this repository is intended for our internal use. It is public, but
> it comes with no support and no warranty: if you use it, you do so entirely
> at your own risk.

A self-hosted notes workspace for a team: pages in a real parent/child tree,
wiki-style links with backlinks, a whiteboard on every page, and an MCP
endpoint so agents can read the same relations people see.

One Rust codebase builds the server, a desktop app and the browser app. The
interface is drawn with [GPUI](https://www.gpui.rs) (through `gpui-kit`), so
desktop and browser run the same code.

## What it does

- **Organizations.** Only the application administrator creates them and
  decides who is a member. People see the organizations they belong to;
  administrators see all of them.
- **People.** Administrators add accounts in **Administration**, and disable
  or delete them there (**⋯** beside a person). A disabled account can be
  enabled again. A deleted one is gone for good, with its API tokens and
  memberships; the pages and files the person made stay, and the page
  history shows them as "Former member".
- **Pages.** Every page has a place in a tree (drag to move or reorder), a
  note written in markdown, and a whiteboard. The note is shown formatted;
  click a block (a paragraph, a list, a code block) to edit its markdown in
  place, and it is formatted again as soon as you leave it. Enter starts the
  next block or the next list item, Shift+Enter breaks a line, and the arrow
  keys move between blocks. **⋯ → Edit as markdown source** opens the whole
  note as one text. Deleting moves a page and its sub-pages to the trash
  (organization menu → **Trash**). Anyone in the organization can restore
  them for 30 days; then they are deleted for good. The organization's
  owners and administrators can also delete a page forever or empty the
  trash sooner.
- **Links.** `[[Page title]]`, `[[Page title|shown text]]` and
  `[text](page:ID)` link pages. Renaming a page updates the links to it. The
  panel beside a page lists its headings (**On this page**: click one to go
  to it), its sub-pages, the pages it links to and the pages linking to it.
- **Pages inside pages.** `![[Page title]]` on a line of its own, or
  `/embed`, shows that page's note there and follows its changes;
  `![[Page title#Heading]]` shows one section. It is read-only in place, a
  click on its name opens it, and long ones fold. On a public link, pages
  outside the link show only their names.
- **Quick switcher.** Ctrl+K (Cmd+K on a Mac; in the desktop app also
  Ctrl+P) opens a box for going anywhere without the mouse. Empty, it lists
  the pages opened last on this device; typing finds pages by title and
  text; Ctrl+Enter makes a page with the typed title. It also runs commands
  (new page, graph, trash, switching organization, account or theme): type
  `>` to see only those. While text is selected in a note, or the caret is
  in a link, Ctrl+K edits the link instead.
- **Search.** The switcher and the box above the page list find the pages
  that hold every word typed, in any order, in the title, the note or on
  the whiteboard's cards. Put words in "double quotes" to find them exactly
  as written. Matches in titles come first, then pages with the words next
  to each other, then the last changed. A page found by what it says opens
  at that place, with the words marked until you click or write in the note.
- **Whiteboard.** The page's own note lies on its whiteboard as the first
  card; editing it there edits the page. Around it go further notes (markdown
  too), cards for other pages, labelled connectors, and freehand drawing with
  a pen and an eraser. A selected card can be drawn larger or smaller
  (**Scale**, 50% to 300%), text and all. What you drag snaps into line with
  the edges and middles of the cards around it, and guide lines show what it
  lines up with; hold Ctrl to place it freely. A connector between two pages
  is a relation between those pages, shown in both pages' relation lists and
  returned to agents.
- **Comments.** Select text in a note and press the speech bubble in the
  toolbar (or Ctrl+Alt+M), or select a card on the whiteboard, to comment on
  it; the comments panel, opened from the page's header, also takes comments
  on the page as a whole. Anyone in the organization can reply, resolve a
  thread and open it again. Commented text is tinted and stays marked while
  the note is edited around it; cards show how many open threads they have.
  You can change and delete your own comments; the organization's owners and
  administrators can delete anyone's. Readers of public links do not see
  comments, and notes kept without a server have none.
- **Mentions and the inbox.** Type `@` in a note, on a whiteboard card or in
  a comment to name someone who can open the page. The bell beside your
  account counts what is new: where you were mentioned, answers in threads
  you wrote in, and comments on pages you made; a click goes to the place. A
  mention is stored as `[@Ann](user:ID)` and shows the name the person has
  now. Text that is imported or rolled back to does not tell anyone.
- **Tasks.** Every to-do (`- [ ]`), on whatever page or whiteboard card, is
  in one list under **Tasks**, by date. Name someone with `@` to give them
  the task, which tells them in their inbox; `/due`, or a click on the date,
  opens a calendar. Ticking works in the list and on the page alike. In the
  markdown a date is written `due:2026-12-31`; Obsidian's `📅 2026-12-31` is
  read too.
- **Live editing.** Notes and whiteboards are CRDT documents
  ([Loro](https://loro.dev)); edits from several people and agents merge
  without locking, and the page header shows who else has the page open.
  You see each other's carets and selected text in the note, and pointers,
  selected cards and drawings, and who writes in which card on the
  whiteboard, each person in the colour of their initials in the header.
  Someone who has not moved for 30 seconds is not shown until they do. The
  markdown source view sends your caret but does not show the others'.
  Cursors are never stored, and readers of public links neither see nor
  send them.
- **Public links.** **Share** gives a page a read-only link that also covers
  its sub-pages, for people without an account. The link stops working when
  sharing is switched off or the page is deleted.
- **Published documentation.** **Publish as documentation…** in the menu at
  the top of the sidebar gives the whole organization one read-only link:
  anyone with it can read every page (new ones included, the trash left
  out), starting from an index of all pages, with a filter by title. Its
  owners and administrators switch it on and off; members see the link.
  Switching it off kills the link; publishing again makes a new one. Search
  engines do not list it, as the app draws the pages itself.
- **Pictures and files.** Paste a picture (a screenshot, an image copied in
  a chat or an image viewer) or drop files from the file manager onto a
  page: pictures and videos show in the note, other files become links. On
  a whiteboard each one becomes a card where it was dropped. Or type `/`
  and choose **Image or video** or **File** to pick them (on a phone, in the
  system's file picker).
- **Uploaded files.** **Administration → Files** lists every file uploaded
  to an organization with its size and the pages that show it, in a note or
  on a whiteboard; files used only by pages in the trash are marked as such.
  Tick files to delete them together, or **Select unused** to tick every
  file no page uses. Nothing is deleted on its own. Over the API:
  `GET /api/admin/orgs/<id>/blobs` and
  `POST /api/admin/orgs/<id>/blobs/delete` with `{"ids": [...]}`.
- **Export.** **Export as .zip** in the organization menu at the top of the
  sidebar downloads everything an organization holds, for any member. The
  zip has one markdown file per page in folders that follow the page tree
  (front matter with the title and dates; links between pages and to files
  become relative paths, so the folder reads well in Obsidian or any
  editor). A page's whiteboard notes are written into its file after its
  note, in the order its connectors lead from the page's own card, then the
  rest top to bottom; connector labels appear in italics. `assets/` holds
  every file uploaded to the organization, including files no page uses any
  more. `.clownnotes/` keeps an exact copy of each page (note, whiteboard
  with positions, sizes, colours, connectors and drawings, comments, and
  settings) for importing back. Imported comments keep their authors' names
  but belong to no account, and are marked "via import". Pages in the trash are left out. Over the API:
  `GET /api/orgs/<id>/export` with the usual token.
- **Import.** **Import…** in the same menu, or **Import here…** on a page's
  menu (to bring the pages in under it), takes any of: a ClownNotes export,
  which comes back exactly (whiteboards, icons, files and links included);
  an AFFiNE workspace backup (`.affine`) or snapshot archive; a zip of
  markdown files, such as an Obsidian vault or a Notion "Markdown & CSV"
  export; or a single `.md` file. In markdown, folders become pages holding
  their files, relative links and `[[wikilinks]]` become links between the
  new pages, pictures and other linked files (also Obsidian's
  `![[picture.png]]`) are uploaded, front matter gives the title and icon,
  and Notion's ids are taken off the names. What could not come over as it
  was is listed when the import ends. Administrators can also import into a
  new organization from **Administration → Import**. Over the API:
  `POST /api/orgs/<id>/import?parent=<page id>&file=<name>` with the file as
  the body.
- **Signing in with GitHub** (optional, off unless set up, see Settings).
  There is no sign-up: a GitHub account signs in only to the ClownNotes
  account it was linked to. After signing in with their password, people
  link their own account from the account menu at the bottom of the sidebar
  (**Link GitHub account**) and can unlink it there; administrators see the linked
  login in **Administration** and can unlink it too. Passwords keep working,
  so unlinking never locks anyone out. The desktop app opens the sign-in in
  the system browser and waits for it to finish.
- **Local notes.** The desktop app also works without a server, with the
  notes in files on the computer (see [Local notes](#local-notes)).
- **Google Drive sync.** Or without a server but on several computers: the
  desktop app keeps the notes on each computer and syncs them through the
  person's own Google Drive (see [Google Drive](#google-drive)).
- **Accounts.** The app keeps several servers signed in at once, besides the
  local notes and Google Drive: the account menu at the bottom of the
  sidebar lists them. Each one opens again on the organization and page
  it was left on. **Add account…** signs in to another server, and the
  sign-in screen offers the accounts already on the device. **Sign out**
  removes only the account that is open. A browser client served by its own
  server stays with that server.
- **Addresses.** In the browser the address follows what is open
  (`#/page/<id>`, `#/page/<id>/board`, `#/share/<token>`), so reloading stays
  on the same page, Back and Forward work, and a copied address opens that
  page for anyone who may see it. The desktop app reopens the last page.
- **Agents (MCP).** `POST /mcp` speaks the Model Context Protocol over HTTP.
  An agent acts as the person whose API token it presents.
- **Light and dark.** The look follows the system; the sun/moon button at
  the bottom of the sidebar switches to light, dark, and back to the system.

There is no billing, no telemetry and no call to any outside service: fonts
and icons are served by your own server. (GitHub sign-in, when you turn it
on, is the one exception: the server then talks to GitHub while someone
signs in.)

The browser app also works on a phone (page list and page take turns on a
narrow screen; the whiteboard takes touch drags and pinch).

The **Android app** (Android 10 and newer) does what the desktop app does:
sign in to a server, local notes, and Google Drive sync (which needs Google
Play services). The **Android app** workflow builds an APK on every push
(the `clownnotes-android-debug` artifact) and, for a `v*` tag, a release APK
attached to the release; both are signed with the key in the repository
secrets `ANDROID_KEYSTORE` (base64), `ANDROID_KEYSTORE_PASSWORD`,
`ANDROID_KEY_ALIAS` and `ANDROID_KEY_PASSWORD`, so each installs over the
last. Locally: `scripts/build-android.sh` (needs the Android SDK, NDK r27
and `cargo-ndk`).

Not built yet: an iOS app (not planned for now), editing that hides the markdown markers while you type inside a block,
resizing drawings (they can be moved and erased).
Public links show the page as it was when opened; they do not follow live
edits until reloaded.

## Run the server

### With Docker

A ready image is published for every change to `main` and every release:

```sh
docker run -d --name clownnotes -p 8787:8787 -v clownnotes-data:/data \
  -e CLOWN_ADMIN_USER=admin -e CLOWN_ADMIN_PASSWORD='choose-a-password' \
  ghcr.io/clownsprod/clownnotes:latest
```

`:latest` follows `main`; release tags such as `:0.1.0` stay fixed. To build
the image yourself:

```sh
docker build -t clownnotes .
docker run -d --name clownnotes -p 8787:8787 -v clownnotes-data:/data \
  -e CLOWN_ADMIN_USER=admin -e CLOWN_ADMIN_PASSWORD='choose-a-password' \
  clownnotes
```

Open `http://localhost:8787` and sign in. The first build compiles the whole
interface toolkit to WebAssembly and takes a while.

### From source

You need Rust (stable, picked up from `rust-toolchain.toml`), Python 3, gzip
and the `wasm-bindgen` CLI in the version pinned in `Cargo.lock`:

```sh
cargo install wasm-bindgen-cli --version 0.2.130 --locked
./scripts/build-web.sh --dist        # browser app into web/pkg
cargo build --release -p clown-server
CLOWN_ADMIN_PASSWORD='choose-a-password' ./target/release/clown-server
```

### Settings

| Variable | Default | Meaning |
| --- | --- | --- |
| `CLOWN_BIND` | `0.0.0.0:8787` | Address to listen on. |
| `CLOWN_DATA_DIR` | `./data` | Where `clownnotes.db` (SQLite) lives. Back up this directory. |
| `CLOWN_WEB_DIR` | `./web` | The built browser app to serve. |
| `CLOWN_ADMIN_USER` | `admin` | Name of the first administrator. |
| `CLOWN_ADMIN_PASSWORD` | generated | Its password. Used only when the database has no administrator yet; if unset, a password is generated and printed once in the log. |
| `CLOWN_GITHUB_CLIENT_ID`, `CLOWN_GITHUB_CLIENT_SECRET` | unset | A GitHub OAuth app's credentials. Signing in with GitHub is on only when both are set. |
| `CLOWN_PUBLIC_URL` | unset | The server's public address, such as `https://notes.example.com`. Required with GitHub. |
| `CLOWN_GITHUB_URL`, `CLOWN_GITHUB_API_URL` | `https://github.com`, `https://api.github.com` | For GitHub Enterprise Server: its address, and its API (default `<CLOWN_GITHUB_URL>/api/v3`). |
| `CLOWN_CLIENT_ORIGINS` | unset | Comma-separated origins of browser apps hosted elsewhere (see below) that may receive a GitHub sign-in, such as `https://app.example.org`. The server's own origin is always allowed. |

To turn on GitHub sign-in, create an OAuth app at GitHub (**Settings →
Developer settings → OAuth Apps**) with the callback URL
`<CLOWN_PUBLIC_URL>/api/auth/github/callback`, and give the server its
client id and a client secret. Keep the secret out of version control. The
app asks GitHub for no permissions: it reads only the account's id and
login.

The server speaks plain HTTP. Put it behind a reverse proxy that terminates
TLS (and forwards WebSocket upgrades for `/api/ws`) before exposing it beyond
a trusted network.

### First steps

1. Sign in as the administrator.
2. Open the account menu at the bottom of the sidebar → **Administration**.
3. Add people, create an organization, and add its members.

### The browser app on another host

The server serves the browser app itself, which is all most installations
need. The contents of `web/` can also be hosted anywhere else as static
files: opened from a host that is not a ClownNotes server, the app asks for
the server address when signing in, and public links made there carry it
(`#/share/<token>?server=<address>`). The server accepts requests from any
origin; access is by token, not by cookie.

## Desktop app

Builds for Linux, Windows and macOS are attached to each
[release](https://github.com/ClownsProd/clownnotes/releases); builds of the
latest `main` are under the **Desktop app** workflow in the Actions tab
(those do not keep file permissions: on Linux, run `chmod +x clownnotes`
after unzipping). The macOS app is not notarized: open it the first time
with right-click → **Open**.

To build it yourself:

```sh
cargo run --release -p clown-app --bin clownnotes
```

On first start it asks for the server address, or offers **Use without a
server** (local notes, kept only on this computer) and **Use Google Drive**
(local notes synced through Google Drive); see below. On Debian or
Ubuntu the build needs these packages:

```sh
sudo apt install -y pkg-config clang libasound2-dev libfontconfig-dev \
  libwayland-dev libx11-xcb-dev libxcb1-dev libxkbcommon-x11-dev \
  libssl-dev libzstd-dev libvulkan1 mesa-vulkan-drivers
```

The session is kept in `settings.json` in the `clownnotes` folder of your
configuration directory (`~/.config/clownnotes` on Linux).

### Local notes

**Use without a server** on the sign-in screen opens a workspace that lives
in files on this computer. Pages, notes, whiteboards, the page tree, the
trash, links between pages, search, the graph and pictures all work as with a
server; accounts, public links, page history, publishing, import and export
and agents (MCP) need a server and are left out. The app reopens local notes
on the next start until **Close local notes** in the account menu at the
bottom of the sidebar.

**Files** in the menu at the top of the sidebar lists the uploaded files with the pages that use
them, and deletes the ones you tick (**Select unused** ticks the files no
page uses).

The files are in `clownnotes/workspaces/<id>/` in your data directory
(`~/.local/share` on Linux): `workspace.loro` holds the page tree,
`pages/<id>.loro` each page, and `blobs/` the uploaded files. Copy that
folder to back it up.

### Google Drive

**Use Google Drive** on the sign-in screen signs in to Google in the system
browser (on Android, in Google's own account chooser), then works like local notes, synced through that Google account's
Drive: edits on one computer show up on the others within about 20 seconds,
also in a page that is open there, and edits made offline merge when the
computers are back online. The first computer makes a workspace "My notes";
the others load it from Drive. The line at the bottom of the sidebar says
whether everything is synced. If Google stops accepting the sign-in (access
removed in the Google account, password changed), it says **Not syncing**
with a **Sign in** button; edits keep being saved on the computer meanwhile
and go up once signed in again. **Sign out of Google Drive** in the sidebar
menu forgets the sign-in; the notes stay on the computer, in
`clownnotes/drive/<account>/` in your data directory.

ClownNotes asks only for the `drive.file` permission: it sees the files it
made and nothing else in the Drive. Its files are in a folder **ClownNotes**
in My Drive: per workspace, each computer writes its own copy of the
documents it changed under `replicas/`, and uploaded files are in `blobs/`.
Leave them as they are; deleting them there loses what was only on Drive.
A file deleted under **Files** is deleted on the other computers too, and
its copy on Drive goes to the Drive trash, where Google keeps it for 30 days.

Drive sync needs a Google OAuth client, made once by whoever builds or runs
the app:

1. In the [Google Cloud console](https://console.cloud.google.com), create a
   project and enable the **Google Drive API** for it.
2. In **Google Auth Platform**, set up the consent screen (audience
   **External**, or **Internal** with Google Workspace), add the scope
   `https://www.googleapis.com/auth/drive.file`, and under **Audience**
   publish the app. A project left in "Testing" signs people out every 7
   days.
3. Under **Clients**, create a client of type **Desktop app**. For the
   Android app, also create one of type **Android** with the package name
   `org.clwn.clownnotes` and the SHA-1 of the key the APK is signed with
   (`keytool -list -v -keystore … -alias …`). Nothing of it goes into the
   build: Google Play services finds it by the package and the key.
4. Build with the client built in:
   `CLOWN_GOOGLE_CLIENT_ID=… CLOWN_GOOGLE_CLIENT_SECRET=… cargo build --release -p clown-app --bin clownnotes`.
   The **Desktop app** workflow does this with repository secrets of the
   same names. Google treats a desktop client's secret as not confidential,
   since it ships inside the app. Without a built-in client, or to use a
   different one, enter it under **Google client…** on the sign-in screen.

Drive sync in the browser app is planned.

## Agents over MCP

1. In the app, open the account menu at the bottom of the sidebar → **API
   tokens for agents** and create a token. Tick the organizations it is for,
   or none for all you can open (now and later); **Organizations…** on a
   token changes that. The token is shown once.
2. Point the agent at `https://your-server/mcp` with the token as a Bearer
   credential. For Claude Code:

   ```sh
   claude mcp add --transport http clownnotes https://your-server/mcp \
     --header "Authorization: Bearer cnp_..."
   ```

The agent can do what the token's owner can do in the organizations the
token reaches: other organizations look as if they did not exist. No token
reaches the administration, the token list or the owner's account (password,
GitHub), even an administrator's. Over the API: `POST /api/tokens` with
`{"name": …, "orgs": [ids]}` and `PATCH /api/tokens/<id>` with
`{"orgs": [ids]}`, both only for someone signed in.

| Tool | Purpose |
| --- | --- |
| `list_orgs` | Organizations the token reaches. |
| `get_page_tree` | All pages of an organization with their parents. |
| `get_page` | A page's body and relations. |
| `search_pages` | Find pages holding all the given words in their title, body or whiteboard cards; a part in double quotes matches exactly. |
| `get_page_relations` | Ancestors, sub-pages, outgoing and incoming links of a page. |
| `get_whiteboard` | A page's whiteboard: cards, connectors, and the relations they express, such as `Spec -[implements]-> Roadmap`. |
| `get_org_graph` | Every page and every relation (parent, link, whiteboard) of an organization. |
| `create_page`, `update_page`, `move_page`, `delete_page` | Edit pages and the tree. |
| `list_tasks`, `set_task_done` | The to-dos on all pages, by person and date, and ticking them. |
| `list_people` | Who can be mentioned in an organization, as `[@Name](user:ID)`. |
| `list_comments`, `add_comment`, `resolve_thread` | Read and write comments on a page, a piece of its text or a whiteboard card. They show the token's name. |
| `list_inbox` | What the token's owner was told: mentions, answers and comments. |
| `whiteboard_add_card`, `whiteboard_connect`, `whiteboard_remove` | Edit a whiteboard. A card can be given a `scale` (1 is the usual size). |

## Layout of the code

| Path | Contents |
| --- | --- |
| `crates/core` | Shared types, link parsing, tree ordering, the page document (text and whiteboard) and the sync messages. |
| `crates/server` | HTTP API, WebSocket sync, MCP endpoint, SQLite store. |
| `crates/app` | The GPUI client; builds as a desktop binary and as WebAssembly. Local notes are in `local.rs`, Google sign-in in `google.rs`, Drive in `drive.rs` and sync in `sync.rs`. |
| `web` | The page that hosts the browser app. |
| `scripts/build-web.sh` | Builds the browser app. |
| `scripts/smoke.py` | End-to-end check of a running server: `smoke.py URL ADMIN_USER ADMIN_PASSWORD`. |

```sh
cargo test -p clown-core -p clown-server -p clown-app
```

## License

[Apache License 2.0](LICENSE), copyright 2026 ClownsProd. Third-party code and
fonts in this repository keep their own licenses, found next to them in
`vendor/` and `crates/app/fonts/`.
