# sshelf

A fast terminal UI for your `~/.ssh/config`, written in Rust. Inspired by
[lazyssh](https://github.com/adembc/lazyssh), with the features its issue
tracker asked for most.

```
 ⌁ sshelf  ~/.ssh/config · 24 hosts · sort name ↑                    ⇄ 1 tunnel
╭ Hosts ─────────────────────────────╮╭ db ──────────────────────────────────────╮
│▾ ★ Pinned 1                        ││db                                        │
│  ● web-prod  deploy@192.0.2.10 12ms││postgres@192.0.2.20:22                    │
│▾ work 3                            ││◆ behind a jump host · g to test through  │
│  ▾ prod 2                          ││Group         work/prod                   │
│    ◆ db  postgres@192.0.2.20  jump ││Tags          #db #eu                     │
│▸ Ungrouped 12                      ││Defined in    ~/.ssh/conf.d/work.conf:4   │
│▸ Patterns & Match 3                ││Options …  Inherited (Host *) …           │
╰────────────────────────────────────╯╰──────────────────────────────────────────╯
```

## Features

- **Your config stays yours.** A lossless parser rewrites only the lines you
  changed: comments, indentation, `Key=value` style, quoting, CRLF and
  `ProxyCommand` lines are kept as they are.
- **`Include` support.** Hosts from included files (globs, `~`, nesting) are
  listed, and edits are written back to the file that defines the host.
- **`Host *`, patterns and `Match`** are shown in their own section. Each host's
  details show what it inherits from them, via `ssh -G`.
- **Safe writes.** New hosts go *before* a trailing `Host *`. Writes are atomic.
  A symlinked config stays a symlink, and file permissions are preserved. You get
  a one-time `config.sshelf-original` plus the last 10 snapshots in
  `$XDG_STATE_HOME/sshelf/backups`. A duplicate `Host` name is flagged ⚠, since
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
- **Files.** Run scp up or down with path completion, open an sftp shell, or
  copy a ready-made scp/sshfs command.
- **Keys.** `ssh-copy-id` a key to a host, generate an ed25519 key, assign a key
  to a host (`IdentityFile` + `IdentitiesOnly`), or copy a public key.
- **Extras.** Interface in 12 languages (follows the system locale), read-only mode, a custom config path, XDG paths, three themes,
  mouse support, terminal title while connected, an optional exit after the
  session, and `--list` for scripts.

sshelf never stores passwords. Use keys or an agent; for password logins, ssh
asks for the password itself.

## Install

```sh
cargo install --path .
```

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
| `x` | scp, sftp, sshfs | `K` | keys |
| `i` | import known_hosts | `T` | theme |

In forms: `Tab`/`↑↓` move between fields, `Ctrl+←/→` switch tabs, `Ctrl+S`
saves, `Esc` cancels.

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

To try a translation without rebuilding, put the file in
`$XDG_CONFIG_HOME/sshelf/locales/<code>.toml`. A file there also overrides
a built-in language of the same code. Missing strings fall back to English,
and the first problem found is shown in the status bar.

## Files

| Path | What |
|---|---|
| `$XDG_CONFIG_HOME/sshelf/config.toml` | settings (see below) |
| `$XDG_DATA_HOME/sshelf/meta.json` | tags, groups, pins, notes, history |
| `$XDG_STATE_HOME/sshelf/backups/` | config snapshots |
| `$XDG_CONFIG_HOME/sshelf/locales/` | extra or overriding translations |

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
set_terminal_title = true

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
