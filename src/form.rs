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
            name: tr!(tab_basic),
            fields: vec![
                f("Host", FKey::Patterns, Text, tr!(fh_host)),
                o("HostName", Text, tr!(fh_hostname)),
                o("User", Text, tr!(fh_user)),
                o("Port", Text, tr!(fh_port)),
                o("IdentityFile", Multi, tr!(fh_identity)),
                f(tr!(lbl_group), FKey::Group, Text, tr!(fh_group)),
                f(tr!(lbl_tags), FKey::Tags, Text, tr!(fh_tags)),
                f(tr!(lbl_note), FKey::Note, Text, tr!(fh_note)),
            ],
        },
        Tab {
            name: tr!(tab_connection),
            fields: vec![
                o("ProxyJump", Text, tr!(fh_proxyjump)),
                o("ProxyCommand", Text, tr!(fh_proxycommand)),
                o("ConnectTimeout", Text, tr!(fh_seconds)),
                o("ServerAliveInterval", Text, tr!(fh_alive_interval)),
                o("ServerAliveCountMax", Text, tr!(fh_alive_count)),
                o("Compression", Choice(YES_NO), tr!(fh_choice)),
                o(
                    "ControlMaster",
                    Choice(&["", "auto", "autoask", "yes", "no", "ask"]),
                    tr!(fh_control_master),
                ),
                o("ControlPath", Text, tr!(fh_control_path)),
                o("ControlPersist", Text, tr!(fh_control_persist)),
                o(
                    "RequestTTY",
                    Choice(&["", "yes", "no", "force", "auto"]),
                    tr!(fh_choice),
                ),
                o("RemoteCommand", Text, tr!(fh_remote_command)),
            ],
        },
        Tab {
            name: tr!(tab_forwarding),
            fields: vec![
                o("LocalForward", Multi, tr!(fh_local_forward)),
                o("RemoteForward", Multi, tr!(fh_remote_forward)),
                o("DynamicForward", Multi, tr!(fh_dynamic_forward)),
                o("ForwardAgent", Choice(YES_NO), tr!(fh_choice)),
                o("ForwardX11", Choice(YES_NO), tr!(fh_choice)),
                o("ExitOnForwardFailure", Choice(YES_NO), tr!(fh_choice)),
            ],
        },
        Tab {
            name: tr!(tab_auth),
            fields: vec![
                o("IdentitiesOnly", Choice(YES_NO), tr!(fh_identities_only)),
                o("PreferredAuthentications", Text, tr!(fh_preferred_auth)),
                o("PubkeyAuthentication", Choice(YES_NO), tr!(fh_choice)),
                o("PasswordAuthentication", Choice(YES_NO), tr!(fh_choice)),
                o(
                    "AddKeysToAgent",
                    Choice(&["", "yes", "no", "ask", "confirm"]),
                    tr!(fh_choice),
                ),
                o("IdentityAgent", Text, tr!(fh_identity_agent)),
                o("CertificateFile", Multi, tr!(fh_certificate)),
                o(
                    "StrictHostKeyChecking",
                    Choice(&["", "yes", "accept-new", "no", "ask"]),
                    tr!(fh_choice),
                ),
                o("UserKnownHostsFile", Text, tr!(fh_known_hosts)),
            ],
        },
        Tab {
            name: tr!(tab_advanced),
            fields: vec![f(
                tr!(options_title),
                FKey::Advanced,
                Kind::Advanced,
                tr!(fh_advanced),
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
                                return Err(tr!(err_port, val));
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
                                        return Err(tr!(err_adv_block, n + 1, key));
                                    }
                                    if value.is_empty() {
                                        return Err(tr!(err_adv_value, n + 1, key));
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
            return Err(tr!(err_host_required).into());
        }
        if !self.allow_wildcards && patterns.iter().all(|p| is_wildcard(p)) {
            return Err(tr!(err_host_wildcard).into());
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
