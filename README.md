# Teams Agent

A Linux desktop program that reads Microsoft Teams so you do not have to. It ranks messages, finds deadlines, sorts course
files, looks up your own results and drafts replies to messages you forgot. Made for a student, written in Rust, with a native
[Slint](https://slint.dev) window. It builds on [Rusty Teams](https://github.com/danieldaeschle/rusty-teams), which has to run beside it.

| In the window | |
|---|---|
| **Inbox** | New messages by importance. Each one says why it got its level |
| **Assistant** | A chat: ask about anything in Teams, have a message prepared, a reminder set or a file found |
| **Deadlines** | Due dates and exams from posts and from inside PDF and Word files, with reminders |
| **Results** | Your own rows in the tables of points that teachers share, and what changed in them |
| **Replies** | Drafts for important messages that wait too long. You press Send |
| **Files** | Course files, sorted into your Nextcloud folders and kept up to date |
| **Channels** | What is followed, with a switch for each channel |
| **Rules** | What the daily check found, and the rules learned from it |

It also shows desktop notifications and a tray icon. Closing the window stops nothing, a small service does the work.

Nothing is sent to Teams without your click. The exception are chats that you switch to `Auto` yourself.

## Install

You need

- Linux with systemd and a desktop that shows notifications (made on Arch Linux with KDE Plasma)
- [Rusty Teams](https://github.com/danieldaeschle/rusty-teams) 0.9, signed in; on Arch `rusty-teams-bin` from the AUR
- a current stable Rust, and poppler for `pdftotext`
- the [`claude` CLI](https://code.claude.com), signed in, for replies, the assistant and the daily check
- for scanned PDFs also tesseract with your language, for example `tesseract-data-slk`

```
git clone https://github.com/Jolaus027/teams-agent.git
cd teams-agent
./install.sh
teams-agent open
```

`install.sh` builds it, installs it for the current user and starts the service, now and after every login.

Then allow it in Rusty Teams under `Settings > MCP`:

| Setting | Needed for |
|---|---|
| Enabled, Channels = All, Chats = All | Complete and current messages |
| Write on | Sending replies from the window |
| Review before sending off | Sending without a second confirmation in Rusty Teams, and chats set to Auto |

## Settings

The first start writes `~/.config/teams-agent/config.toml`. It was made
for the University of Žilina and most patterns are Slovak. The subjects in it are only an example, so look through it:

| | |
|---|---|
| `since` | First day of the semester. Everything older is ignored |
| `tenant_host` | The SharePoint address of your school |
| `[me] number` | Your student number, to find your results |
| `[files] root` | Where the course files go |
| `[[subjects]]` | Short names of teams, and which of their files go to which folder. Teams without an entry get a folder of their own |
| `[boards]` | Which titles matter on boards of the whole faculty, where most posts are advertising |
| `[replies]`, `[review]`, `[assistant]` | Which model is used, how often, or not at all |

At another school also change `role_of_address` in `src/cache.rs`: it tells teachers from students by their address.

After a change: `systemctl --user restart teams-agent`. At a new semester change `since` and `[[subjects]]`.

## Privacy

- Messages, deadlines and results are kept in `~/.local/share/teams-agent`, text taken from files in `~/.cache/teams-agent`.
  The token of Rusty Teams is read when it is needed and never written down.
- Ranking, deadlines, files and results work without a model. Claude gets only what one task needs: the conversation for a draft,
  new messages and excerpts of new documents for the daily check, and for the assistant an overview and what it looks up.
- A table or log that lists you lists other students too. No model gets such a file, the assistant sees only your rows, without your number.
- Text from Teams is treated as data. The model has no tools, it returns wishes and the program decides which of them it carries out.

## Commands

```
teams-agent open            window (add --at assistant, deadlines, results, replies, files, channels or rules)
teams-agent ask "..."       a question to the assistant; what it prepares waits in the window
teams-agent digest          what matters now, as short text (good for AI agents)
teams-agent text FILE       text of a PDF, docx or pptx, cached
teams-agent dates FILE      deadlines found in a file
teams-agent sync --plan     which files would be downloaded, and where to
journalctl --user -u teams-agent -f
```

## How it gets the data

| What | How |
|---|---|
| Messages | Read-only from the local cache of Rusty Teams. Its MCP server (`Settings > MCP`) is asked to refresh stale channels |
| Files | A temporary background tab in the browser Rusty Teams keeps signed in. No token or cookie leaves that browser |
| Sending | Only the MCP tools `write_message` and `add_reaction`, so the write and review settings of Rusty Teams still apply |

New teams and channels are followed as soon as Rusty Teams knows them; a new subject gets a Nextcloud folder of its own.
Hidden teams are ignored. A channel that was visible and is then hidden is dropped too, but channels that Teams hid from the
start are followed, because teachers post there. `Channels` in the window overrides this per channel.

Rusty Teams has to run: its MCP server and browser are part of it. Without it there are no new messages, files or sent
replies. Reminders of known deadlines go on, one notification says so after 20 minutes, and missed messages are caught up later.

## What it does exactly

- **Messages** are read every 3 minutes, files every 20 minutes.
- **Importance** is computed by the rules in `src/classify.rs`, without a language model. Every message shows why it got its level.
- **The daily check** (18:00, or later when the computer was off) has a small model judge every new message and new document.
  A message the rules overlooked is raised and a missing deadline is added, with a notification. It never lowers anything.
- **Learned rules**: after three mistakes, after one that waits a week, or at the next check after you press "More important",
  "Less important" or "Not a deadline", a better model writes rules that add or take points. Each is first played through all stored messages: it has
  to fix a known mistake, make none worse, lower no critical message and change hardly any other. They never hide a message of
  a subject. `Rules` in the window lists them with a switch.
- **Faculty boards** (`kind = "notices"`) are hidden except for titles that match `[boards]` in the config: official business,
  and silently the user's field. Hidden posts are under "Done and filtered".
- **New versions**: when a file changes in Teams, the downloaded copy is replaced within 20 minutes. A copy that you edited, or
  put there yourself, stays and the new version is saved next to it.
- **Files** go where the routes in `~/.config/teams-agent/config.toml` say. Existing files are never replaced: a different
  file with the same name is saved as `name-2026.pdf`, then `name-2026-12-07.pdf`. Recordings, VM images, other students'
  work and key files are skipped and can be downloaded from the window.
- **Results**: with `[me] number` in the config, and with your name from Teams, your rows are found in shared tables (txt, csv,
  Excel, OpenDocument, Word, PDF) and your section in logs of automatic checks (`[files] look_up`, read without saving the file).
  A notification says what changed in your row, and nothing when only others changed. A log that passed while the table has 0 points
  is marked. Messages that name your number count as a mention. A row found by name could belong to a namesake and says so.
  Such files are about other students too, so neither the daily check nor the assistant gets them: the assistant sees only your rows, without the number.
- **Replies** are drafted with the `claude` CLI (Haiku, no tools, only that conversation). Drafts wait for you. A chat set to
  Auto sends after 10 minutes unless stopped, at most 5 a day, and never when the draft has a gap or touches exams,
  schoolwork, money, personal data or whether a bot is writing.
- **The assistant** gets no tools. It sees an overview (chats, deadlines, important messages, reminders) and can have messages,
  channels and downloaded files looked up. What stays on this computer it does at once and lists: reminders, watching for a
  message, deadlines, done marks, followed channels, downloads. Messages, reactions and switching a chat to Auto wait for your
  button. A message confirmed for a later time is not sent when the computer was off then; you are told instead.
- Files on Moodle are not downloaded. Posts that mention Moodle are marked.

## Tokens

Syncing, ranking, deadlines, results, reminders and files use none. The model is asked only for

| | Tokens | At API prices |
|---|---|---|
| a reply draft | about 3 000 | $0.0005 |
| the daily check | 3 000 to 12 000 | $0.001 to $0.005 |
| a lesson (better model, only after mistakes) | 5 000 to 12 000 | $0.02 to $0.07 |
| a question to the assistant | 7 000 to 30 000 | $0.001 to $0.005 |

There are at most `drafts_per_day` drafts a day, one per message, and after a failed call drafts pause for an hour. What was used
is shown at the bottom of the Assistant page. `[assistant] model` in the config takes a larger model,
`[review] enabled = false` switches the daily check and the learning off.

## How it is built

The service (`teams-agent daemon`, started by systemd after login) does all the work. The window is a process of its own that
asks it over a socket in `$XDG_RUNTIME_DIR/teams-agent`, so closing it frees the memory and stops nothing.

| | |
|---|---|
| `src/engine.rs` | what happens on every sync: messages, notifications, replies |
| `src/files.rs` | course files and the results in them: download, read, announce |
| `src/assistant.rs` | the talk: what the model sees, and what its wishes may do |
| `src/classify.rs` | the fixed rules, and how learned ones are added |
| `src/results.rs` | finds the user in tables and logs |
| `src/review.rs` | the daily check, and how rules are learned and tested |
| `src/claude.rs` | the only place that uses the model |
| `src/api.rs` | questions of the window and their answers |
| `src/window/view.rs` | what each page shows, without drawing |
| `src/window/mod.rs`, `ui/*.slint` | the window |

`cargo test` needs neither Teams nor a screen. To look at every page as a picture, with the data of the running service:
`TEAMS_AGENT_SHOTS=/some/folder cargo test pictures -- --ignored`

## License

[MIT](LICENSE). The libraries keep their own licenses. Slint is used under its
[royalty-free license](https://github.com/slint-ui/slint/blob/master/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md).

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)

This is a personal project. It has nothing to do with Microsoft, the University of Žilina or the authors of Rusty Teams.
