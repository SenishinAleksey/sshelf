# sshelf

**An SSH host manager and a full SFTP file manager in one terminal app**, written
in Rust.

- **Hosts.** Browse, search, edit and connect to everything in your
  `~/.ssh/config`, without losing a comment or a space in it.
- **Files.** Press `x` on a host to get two panels, this computer and the server.
  Copy files and whole folders both ways in the background, rename, delete and
  create folders. It uses the `ssh` you already have, with the same keys, agent
  and jump hosts, and needs nothing but SFTP on the server.

![sshelf demo](demo/demo.gif)

## Features

- **File manager.** Your files and the server's side by side, over SFTP. Files
  and folders are copied in the background, through a queue with progress and
  questions, while you browse, use other hosts or work in an ssh session.
  Rename, delete and create folders on both sides. See
  [File manager](#file-manager).
- **Your config stays yours.** A lossless parser rewrites only the lines you
  changed: comments, indentation, `Key=value` style, quoting, CRLF and
  `ProxyCommand` lines are kept as they are.
- **`Include` support.** Hosts from included files (globs, `~`, nesting) are
  listed, and edits are written back to the file that defines the host.
- **`Host *`, patterns and `Match`** are shown in their own section. Each host's
  details show what it inherits from them, via `ssh -G`.
- **Safe writes.** New hosts go *before* a trailing `Host *`. Writes are atomic.
  A symlinked config stays a symlink, and file permissions are preserved. You get
  a one-time `config.sshelf-original` plus the last 10 snapshots in the
  [`backups` folder](#files). A duplicate `Host` name is flagged ⚠, since
  ssh only uses the first one.
- **Organize.** Pins, tags, notes, nested groups (`work/prod`). You can sort by
  name, last login or login count. Fuzzy search covers name, aliases, address,
  user, tags, group and note. While you search, letters are text and never
  trigger shortcuts.
- **Reachability.** Hosts are checked over TCP in the background and shown with
  their latency. Hosts behind `ProxyJump` are marked; press `g` to test them
  through the jump host.
- **Full editor.** Tabbed form with Basic, Connection, Forwarding, Auth and
  Advanced tabs. The Advanced tab takes any other option as free text. `Ctrl+O`
  picks a key from `~/.ssh`.
- **Clone** a host, or **import** hosts from `known_hosts`.
- **Tunnels.** Start `-L/-R/-D` forwards, or a host's configured forwards, in
  the background. A panel shows each tunnel's status and log and lets you stop
  it.
- **scp and sshfs.** Run scp up or down with path completion, open an sftp shell,
  or copy a ready-made scp/sshfs command.
- **Keys.** `ssh-copy-id` a key to a host, generate an ed25519 key, assign a key
  to a host (`IdentityFile` + `IdentitiesOnly`), or copy a public key.
- **Extras.** Interface in 12 languages (follows the system locale), read-only mode, a custom config path, XDG paths, three themes,
  mouse support, host name in the terminal title and tmux window while connected, an optional exit after the
  session, and `--list` for scripts.

sshelf never stores passwords. Use keys or an agent; for password logins, ssh
asks for the password itself.

## Install

On Linux x86_64 with glibc 2.39 or newer (Ubuntu 24.04, Debian 13, Fedora 40 or
later), take the ready-made binary from the
[latest release](https://github.com/SenishinAleksey/sshelf/releases/latest).

Anywhere else, build it with [Rust](https://rustup.rs) 1.89 or newer:

```sh
cargo install --git https://github.com/SenishinAleksey/sshelf --locked
```

In a clone of the repository, use `cargo install --path . --locked`. Both put the
program into `~/.cargo/bin`, which has to be in your `PATH`. sshelf runs the `ssh`
of your system, so OpenSSH has to be installed.

## Usage

```sh
sshelf                       # manage ~/.ssh/config
sshelf -F ./other_config     # another file (ssh/scp get -F too)
sshelf --readonly            # never write ssh_config (or SSHELF_READONLY=1)
sshelf --list                # print host names
```

Press `?` inside sshelf for all keys. The common ones:

| Key | Action | Key | Action |
|---|---|---|---|
| `Enter` | connect / toggle group | `/` | fuzzy search |
| `a` `e` `C` `d` | add, edit, clone, delete | `p` `t` `m` `n` | pin, tags, group, note |
| `s` `S` | sort / reverse | `g` `r` | check host / reload all |
| `c` | copy ssh command | `f` `F` | start tunnel / tunnels panel |
| `x` | file manager | `Q` | queue of copies |
| `X` | scp, sftp, sshfs | `K` | keys |
| `i` | import known_hosts | `T` | theme |

In forms: `Tab`/`↑↓` move between fields, `Ctrl+←/→` switch tabs, `Ctrl+S`
saves, `Esc` cancels.

## File manager

`x` on a host opens two panels: this computer on the left, the server on the
right. In a window narrower than 50 columns only the active one is shown. It
connects with the same config, keys, agent and jump hosts as `Enter`.

| Key | Action | Key | Action |
|---|---|---|---|
| `Tab` | other panel | `c` | copy to the other panel's folder |
| `Enter` `→` `l` | open folder | `r` | rename |
| `Backspace` `←` `h` | folder above | `n` | new folder |
| `Space` `*` | mark / invert marks | `d` `Delete` | delete |
| `/` | filter by name | `g` | go to a path |
| `.` | show hidden files | `R` | refresh, reconnect |
| `s` `S` | sort / reverse | `Q` | queue |
| `Esc` | clear filter, then marks, then close | `q` | close |
| `?` | all keys | | |

`c` and `d` work on the marked files, or on the one under the cursor if nothing
is marked.

**The queue** (`Q`, also from the host list) goes on when you close the file
manager or open an ssh session. Nothing is replaced without asking: a file whose
name is taken waits for your answer while the others are copied. The old version
stays whole until the new one is complete. If it can only be written over, sshelf
asks first and warns you. A folder whose name is taken is not asked about: what is
in it is added to the existing folder. Files are copied one at a time, whatever
host they are for.

| Key | Action | Key | Action |
|---|---|---|---|
| `Enter` | answer the question | `r` | retry after an error or a cancel |
| `d` `Delete` | cancel this file | `C` | clear all that has ended |
| `D` | cancel everything | `Esc` `q` | close |

After a lost connection, `r` on one file retries all that failed with it. A file
starts again from the beginning. `C` also clears what has failed or was cancelled,
and that can then not be retried.

The answers to a question, of which it shows those that fit:

| Key | Action | For all of the same `c` |
|---|---|---|
| `o` | replace the file | `O` |
| `s` | skip | `S` |
| `r` | give another name | `N`, which adds a number: `name (1)` |
| `w` | write over the file, if it cannot be replaced | `W` |

Good to know:

- **Deleting is permanent.** There is no trash on either side. sshelf counts what
  is inside and asks first. If the queue still has to copy some of it, the
  question tells how many files or folders would be lost.
- **Passwords.** If the server wants a password, a second factor or a host key
  confirmation, sshelf steps aside and ssh asks in the terminal. On Windows the
  file manager works with keys and an agent only, and an unknown host key is an
  error: connect once with `Enter` first.
- **`--readonly` protects only the ssh config.** Files can still be copied,
  renamed and deleted.
- **Links.** A link to a file is copied as the file. Inside a folder, links to
  folders, broken links and special files such as sockets are skipped and listed
  in the queue. A link to a folder that you choose yourself is copied as a
  folder. Deleting a link never touches what it leads to.
- **Deep folders.** Folders nested more than 64 deep are not copied.
- **Owner and group are not kept.** A new file gets the permissions and the time
  of the source, and a replaced one keeps its own permissions. A new folder does
  not get the time of the source.
- **Versions are compared by size and time.** After an answer for one file,
  sshelf checks before replacing it that it is still the one it asked you about.
  An answer for all replaces whatever is there by then. A change that keeps the
  size and the time, to the second, is not noticed.
- **A source that changes while it is copied** can arrive as a mix of old and
  new. The file then counts as copied, with a warning in the queue.
- **Quit with `q` from the host list.** It asks, then stops the copies and cleans
  up. Closing the terminal window stops a copy at once, and the queue is not
  saved. That, or a lost connection, can leave a `.sshelf-*.part` file in the
  target folder. Before you delete it, check that the file itself is there: on
  some servers the leftover can be the only complete copy.

## Language

The interface ships in English, Chinese (Simplified), French, German, Italian,
Japanese, Polish, Portuguese (Brazil), Russian, Spanish, Turkish and Ukrainian
(`en`, `zh_cn`, `fr`, `de`, `it`, `ja`, `pl`, `pt_br`, `ru`, `es`, `tr`, `uk`).

sshelf picks the language from the system locale (`LANGUAGE`, `LC_ALL`,
`LC_MESSAGES`, `LANG`, then the OS setting). A language without a
translation falls back to English. To force one:

```sh
sshelf --lang ru            # or: language = "ru" in config.toml
```

## Translating

Each language is one TOML file named after its locale code: `locales/en.toml`,
`locales/ru.toml`. `en.toml` is the reference and lists every key.

1. Copy `locales/en.toml` to `locales/<code>.toml`. Use the language code
   (`de`, `fr`), or language plus region (`pt_br`) when the region matters.
   `pt_BR.UTF-8` matches `pt_br.toml` first, then `pt.toml`.
2. In `[meta]`, set `name` and choose a `plural` rule:

   | Rule | Forms per noun | Languages |
   |---|---|---|
   | `one_other` | 2: one, other | English, German, Spanish, Italian, Dutch… |
   | `french` | 2: one (0 and 1), other | French, Brazilian Portuguese |
   | `east_slavic` | 3: one, few, many | Russian, Ukrainian, Belarusian |
   | `polish` | 3: one, few, many | Polish |
   | `czech` | 3: one, few, other | Czech, Slovak |
   | `none` | 1 | Chinese, Japanese, Korean, Turkish… |

3. Translate the `[nouns]`, giving as many forms as the rule needs, and the
   `[strings]`. Keep every `{}` placeholder; they are filled in order. Keep
   leading and trailing spaces where the English has them. Do not translate
   ssh option names (`HostName`, `ProxyJump`…) or key names (`Enter`, `Ctrl+S`).
4. Run `cargo test`. It fails on unknown keys, missing strings, a changed
   number of placeholders, or nouns with the wrong number of forms. Then
   check the result with `cargo run -- --lang <code> -F tests/fixtures/demo/config`.

Files in `locales/` are built into the binary; nothing else needs changing.

To try a translation without rebuilding, save it as
`<code>.toml` in the [`locales` folder](#files). A file there also overrides
a built-in language of the same code. Missing strings fall back to English,
and the first problem found is shown in the status bar.

## Files

| What | Linux | macOS | Windows |
|---|---|---|---|
| `config.toml`: settings (see below) | `~/.config/sshelf` | `~/Library/Application Support/sshelf` | `%APPDATA%\sshelf\config` |
| `locales/`: extra or overriding translations | `~/.config/sshelf` | the same | `%APPDATA%\sshelf\config` |
| `meta.json`: tags, groups, pins, notes, history | `~/.local/share/sshelf` | the same | `%APPDATA%\sshelf\data` |
| `backups/`: config snapshots | `~/.local/state/sshelf` | the same | `%LOCALAPPDATA%\sshelf\data` |

On Linux, `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `XDG_STATE_HOME` are respected.

```toml
theme = "dusk"              # dusk | paper | terminal
language = "auto"           # auto or a locale code: en, ru, …
readonly = false
ssh_config = ""             # default ~/.ssh/config
ssh_bin = "ssh"
exit_after_session = false
kill_tunnels_on_exit = true
ping_on_start = true
ping_timeout_ms = 1500
set_terminal_title = true   # also names the tmux window

[colors]                    # optional overrides: fg dim accent accent2 border
accent = "#7aa2f7"          # sel_bg sel_fg ok warn err tag panel_bg
```

Relative `Include` paths are resolved against the directory of the managed
config file. For `~/.ssh/config` this is `~/.ssh`, which matches ssh.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -- -F tests/fixtures/demo/config   # play without touching your config
```

The demo GIF is recorded with [vhs](https://github.com/charmbracelet/vhs) in a
throwaway `$HOME` (`demo/setup.sh`), so your own config is never shown. The file
manager in it talks to a private `sshd` on 127.0.0.1, so recording needs Linux,
OpenSSH's server and 1.5 GB of free space in `/tmp`:

```sh
cargo build --release && vhs demo/demo.tape
```

## Thanks

To [lazyssh](https://github.com/adembc/lazyssh) for the idea, and to the people in
its issue tracker, whose requests shaped the first features.

## License

[MIT](LICENSE)
