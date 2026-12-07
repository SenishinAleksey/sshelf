//! The add/edit host form: tabs of fields mapped onto ssh options.

use crate::input::TextArea;
use crate::meta::HostMeta;
use crate::sshconfig::{HostEntry, is_wildcard, parse::LineKind, parse::parse_line};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    /// One value per line (repeatable options).
    Multi,
    Choice(&'static [&'static str]),
    /// Free-form `Key value` lines for every other option.
    Advanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FKey {
    Patterns,
    Group,
    Tags,
    Note,
    Opt(&'static str),
    Advanced,
}

#[derive(Debug, Clone)]
pub struct Field {
    pub label: &'static str,
    pub key: FKey,
    pub kind: Kind,
    pub hint: &'static str,
    pub input: TextArea,
}

pub struct Tab {
    pub name: &'static str,
    pub fields: Vec<Field>,
}

const YES_NO: &[&str] = &["", "yes", "no"];

fn f(label: &'static str, key: FKey, kind: Kind, hint: &'static str) -> Field {
    let input = match kind {
        Kind::Multi | Kind::Advanced => TextArea::multi(""),
        _ => TextArea::new(""),
    };
    Field {
        label,
        key,
        kind,
        hint,
        input,
    }
}

fn o(name: &'static str, kind: Kind, hint: &'static str) -> Field {
    f(name, FKey::Opt(name), kind, hint)
}

fn layout() -> Vec<Tab> {
    use Kind::*;
    vec![
        Tab {
            name: "Basic",
            fields: vec![
                f(
                    "Host",
                    FKey::Patterns,
                    Text,
                    "Alias(es) to connect with, space separated: web web.prod",
                ),
                o("HostName", Text, "Real host name or IP address"),
                o(
                    "User",
                    Text,
                    "Remote user name (anything ssh accepts, e.g. user@domain)",
                ),
                o("Port", Text, "Default 22"),
                o(
                    "IdentityFile",
                    Multi,
                    "One key path per line · Ctrl+O to pick from ~/.ssh",
                ),
                f(
                    "Group",
                    FKey::Group,
                    Text,
                    "Folder in the host tree, nested with '/': work/prod",
                ),
                f(
                    "Tags",
                    FKey::Tags,
                    Text,
                    "Comma separated: db, eu, critical",
                ),
                f(
                    "Note",
                    FKey::Note,
                    Text,
                    "Free text shown in the details pane",
                ),
            ],
        },
        Tab {
            name: "Connection",
            fields: vec![
                o(
                    "ProxyJump",
                    Text,
                    "Jump host(s): bastion or user@bastion:22,other",
                ),
                o(
                    "ProxyCommand",
                    Text,
                    "Command used to connect, kept verbatim",
                ),
                o("ConnectTimeout", Text, "Seconds"),
                o("ServerAliveInterval", Text, "Seconds between keepalives"),
                o(
                    "ServerAliveCountMax",
                    Text,
                    "Missed keepalives before disconnect",
                ),
                o("Compression", Choice(YES_NO), "←/→ to change"),
                o(
                    "ControlMaster",
                    Choice(&["", "auto", "autoask", "yes", "no", "ask"]),
                    "Connection sharing",
                ),
                o("ControlPath", Text, "e.g. ~/.ssh/cm-%r@%h:%p"),
                o("ControlPersist", Text, "e.g. 10m or yes"),
                o(
                    "RequestTTY",
                    Choice(&["", "yes", "no", "force", "auto"]),
                    "←/→ to change",
                ),
                o(
                    "RemoteCommand",
                    Text,
                    "Command run on the server after login",
                ),
            ],
        },
        Tab {
            name: "Forwarding",
            fields: vec![
                o("LocalForward", Multi, "One per line: 8080 localhost:80"),
                o("RemoteForward", Multi, "One per line: 9000 localhost:9000"),
                o("DynamicForward", Multi, "One per line: 1080"),
                o("ForwardAgent", Choice(YES_NO), "←/→ to change"),
                o("ForwardX11", Choice(YES_NO), "←/→ to change"),
                o("ExitOnForwardFailure", Choice(YES_NO), "←/→ to change"),
            ],
        },
        Tab {
            name: "Auth",
            fields: vec![
                o(
                    "IdentitiesOnly",
                    Choice(YES_NO),
                    "Only use the IdentityFile keys",
                ),
                o("PreferredAuthentications", Text, "e.g. publickey,password"),
                o("PubkeyAuthentication", Choice(YES_NO), "←/→ to change"),
                o("PasswordAuthentication", Choice(YES_NO), "←/→ to change"),
                o(
                    "AddKeysToAgent",
                    Choice(&["", "yes", "no", "ask", "confirm"]),
                    "←/→ to change",
                ),
                o("IdentityAgent", Text, "Agent socket path or SSH_AUTH_SOCK"),
                o("CertificateFile", Multi, "One per line · Ctrl+O to pick"),
                o(
                    "StrictHostKeyChecking",
                    Choice(&["", "yes", "accept-new", "no", "ask"]),
                    "←/→ to change",
                ),
                o("UserKnownHostsFile", Text, "Path(s), space separated"),
            ],
        },
        Tab {
            name: "Advanced",
            fields: vec![f(
                "Options",
                FKey::Advanced,
                Kind::Advanced,
                "Any other ssh_config option, one 'Key value' per line",
            )],
        },
    ]
}

pub struct HostForm {
    /// Index of the host being edited; None when adding.
    pub editing: Option<usize>,
    pub original_name: Option<String>,
    pub tabs: Vec<Tab>,
    pub tab: usize,
    pub field: usize,
    pub error: Option<String>,
    /// Editing a `Host *`-style entry: wildcard-only patterns are fine.
    pub allow_wildcards: bool,
}

pub struct FormResult {
    pub patterns: Vec<String>,
    pub options: Vec<(String, String)>,
    pub group: String,
    pub tags: Vec<String>,
    pub note: String,
}

impl HostForm {
    pub fn new(
        host: Option<(&HostEntry, usize)>,
        meta: &HostMeta,
        name_override: Option<String>,
    ) -> HostForm {
        let mut tabs = layout();
        let options: Vec<(String, String)> =
            host.map(|(h, _)| h.options.clone()).unwrap_or_default();
        let mut consumed = vec![false; options.len()];
        for tab in &mut tabs {
            for field in &mut tab.fields {
                let value = match field.key {
                    FKey::Patterns => match (&name_override, host) {
                        (Some(n), _) => n.clone(),
                        (None, Some((h, _))) => crate::sshconfig::parse::join_args(&h.patterns),
                        _ => String::new(),
                    },
                    FKey::Group => meta.group.clone(),
                    FKey::Tags => meta.tags.join(", "),
                    FKey::Note => meta.note.clone(),
                    FKey::Opt(name) => {
                        let mut vals = Vec::new();
                        for (i, (k, v)) in options.iter().enumerate() {
                            if !consumed[i] && k.eq_ignore_ascii_case(name) {
                                if field.kind != Kind::Multi && !vals.is_empty() {
                                    continue; // a repeated single-valued key stays in Advanced
                                }
                                consumed[i] = true;
                                vals.push(v.clone());
                            }
                        }
                        vals.join("\n")
                    }
                    FKey::Advanced => String::new(),
                };
                field.input.set(&value);
            }
        }
        let advanced = options
            .iter()
            .zip(&consumed)
            .filter(|(_, c)| !**c)
            .map(|((k, v), _)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(adv) = tabs.last_mut().and_then(|t| t.fields.last_mut()) {
            adv.input.set(&advanced);
        }
        // Put the cursor at the start for a fresh view of every field.
        for t in &mut tabs {
            for fl in &mut t.fields {
                fl.input.row = 0;
                fl.input.col = fl.input.lines[0].chars().count();
            }
        }
        HostForm {
            editing: host.map(|(_, i)| i),
            original_name: host.map(|(h, _)| h.name()),
            tabs,
            tab: 0,
            field: 0,
            error: None,
            allow_wildcards: false,
        }
    }

    pub fn current(&mut self) -> &mut Field {
        &mut self.tabs[self.tab].fields[self.field]
    }

    pub fn next_field(&mut self) {
        let n = self.tabs[self.tab].fields.len();
        if self.field + 1 < n {
            self.field += 1;
        } else if self.tab + 1 < self.tabs.len() {
            self.tab += 1;
            self.field = 0;
        }
    }

    pub fn prev_field(&mut self) {
        if self.field > 0 {
            self.field -= 1;
        } else if self.tab > 0 {
            self.tab -= 1;
            self.field = self.tabs[self.tab].fields.len() - 1;
        }
    }

    pub fn set_tab(&mut self, tab: usize) {
        self.tab = tab.min(self.tabs.len() - 1);
        self.field = 0;
    }

    pub fn cycle_choice(&mut self, forward: bool) {
        let field = self.current();
        let Kind::Choice(opts) = field.kind else {
            return;
        };
        let cur = field.input.value();
        let pos = opts.iter().position(|o| o.eq_ignore_ascii_case(&cur));
        let next = match (pos, forward) {
            (Some(p), true) => (p + 1) % opts.len(),
            (Some(p), false) => (p + opts.len() - 1) % opts.len(),
            (None, _) => 0,
        };
        field.input.set(opts[next]);
    }

    /// Validate and turn the fields into config options + metadata.
    pub fn result(&self) -> Result<FormResult, String> {
        let mut patterns = Vec::new();
        let mut options = Vec::new();
        let mut group = String::new();
        let mut tags = Vec::new();
        let mut note = String::new();
        for tab in &self.tabs {
            for field in &tab.fields {
                let v = field.input.value();
                match field.key {
                    FKey::Patterns => patterns = crate::sshconfig::parse::split_args(&v),
                    FKey::Group => {
                        group = v
                            .split('/')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("/")
                    }
                    FKey::Tags => {
                        tags = v
                            .split(',')
                            .map(|t| t.trim().to_string())
                            .filter(|t| !t.is_empty())
                            .collect()
                    }
                    FKey::Note => note = v.trim().to_string(),
                    FKey::Opt(name) => {
                        for val in field.input.values() {
                            if name == "Port"
                                && val.parse::<u16>().is_err()
                                && !val.starts_with('%')
                            {
                                return Err(format!("Port must be a number, got '{val}'"));
                            }
                            options.push((name.to_string(), val));
                        }
                    }
                    FKey::Advanced => {
                        for (n, line) in field.input.values().iter().enumerate() {
                            match parse_line(line) {
                                LineKind::Directive { key, value } => {
                                    if ["host", "match"]
                                        .iter()
                                        .any(|h| key.eq_ignore_ascii_case(h))
                                    {
                                        return Err(format!(
                                            "Advanced line {}: '{key}' starts a new block and is not allowed here",
                                            n + 1
                                        ));
                                    }
                                    if value.is_empty() {
                                        return Err(format!(
                                            "Advanced line {}: '{key}' has no value",
                                            n + 1
                                        ));
                                    }
                                    options.push((key, value));
                                }
                                _ => continue,
                            }
                        }
                    }
                }
            }
        }
        if patterns.is_empty() {
            return Err("Host is required".into());
        }
        if !self.allow_wildcards && patterns.iter().all(|p| is_wildcard(p)) {
            return Err("Host needs at least one name without wildcards".into());
        }
        Ok(FormResult {
            patterns,
            options,
            group,
            tags,
            note,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sshconfig::parse::BlockKind;

    #[test]
    fn roundtrips_options_through_fields() {
        let host = HostEntry {
            file: 0,
            header: 0,
            kind: BlockKind::Host,
            patterns: vec!["web".into(), "w".into()],
            options: vec![
                ("hostname".into(), "1.2.3.4".into()),
                ("LocalForward".into(), "1 a:1".into()),
                ("SetEnv".into(), "A=1".into()),
                ("LocalForward".into(), "2 a:2".into()),
                ("User".into(), "x".into()),
                ("User".into(), "y".into()),
            ],
            shadowed_by: None,
        };
        let meta = HostMeta {
            tags: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        let form = HostForm::new(Some((&host, 0)), &meta, None);
        let r = form.result().unwrap();
        assert_eq!(r.patterns, vec!["web".to_string(), "w".into()]);
        assert_eq!(r.tags, vec!["a".to_string(), "b".into()]);
        let mut got = r.options.clone();
        got.sort();
        let mut want = vec![
            ("HostName".to_string(), "1.2.3.4".to_string()),
            ("LocalForward".into(), "1 a:1".into()),
            ("LocalForward".into(), "2 a:2".into()),
            ("SetEnv".into(), "A=1".into()),
            ("User".into(), "x".into()),
            ("User".into(), "y".into()),
        ];
        want.sort();
        assert_eq!(got, want);
    }
}
