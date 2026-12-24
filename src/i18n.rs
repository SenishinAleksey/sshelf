//! Interface translations.
//!
//! Every language is a TOML file: `locales/<code>.toml` in the source tree
//! (embedded at build time by `build.rs`) or
//! `$XDG_CONFIG_HOME/sshelf/locales/<code>.toml` (read at startup; it
//! overrides an embedded file of the same code). `en.toml` is the reference:
//! strings missing from another language fall back to English.
//!
//! The language comes from `--lang` / `language` in config.toml, or from the
//! system locale (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, `LANG`, then the OS
//! setting). A language without a locale file falls back to English.

use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::path::Path;
use std::sync::OnceLock;

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/locales.rs"));
}

pub const FALLBACK: &str = "en";

/// `t().key` or, with arguments, the key's template filled in order.
macro_rules! tr {
    ($key:ident) => {
        $crate::i18n::t().$key
    };
    ($key:ident, $($arg:expr),+ $(,)?) => {
        $crate::i18n::fill($crate::i18n::t().$key, &[$(&$arg as &dyn std::fmt::Display),+])
    };
}

pub fn fill(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut parts = template.split("{}");
    if let Some(first) = parts.next() {
        out.push_str(first);
    }
    for (i, part) in parts.enumerate() {
        if let Some(a) = args.get(i) {
            out.push_str(&a.to_string());
        }
        out.push_str(part);
    }
    out
}

// ------------------------------------------------------------ plurals

/// Which form of a noun a count takes. Named in a locale's `[meta] plural`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plural {
    /// `one_other`: 1 → one, else other (English, German, Spanish…). 2 forms.
    OneOther,
    /// `french`: 0 and 1 → one, else other (French, Brazilian Portuguese). 2 forms.
    French,
    /// `east_slavic`: one / few / many (Russian, Ukrainian, Belarusian). 3 forms.
    EastSlavic,
    /// `polish`: one (only 1) / few / many. 3 forms.
    Polish,
    /// `czech`: one / few (2–4) / other (Czech, Slovak). 3 forms.
    Czech,
    /// `none`: no plural (Chinese, Japanese, Korean, Turkish…). 1 form.
    None,
}

impl Plural {
    pub fn from_name(s: &str) -> Option<Plural> {
        Some(match s {
            "" | "one_other" => Plural::OneOther,
            "french" => Plural::French,
            "east_slavic" => Plural::EastSlavic,
            "polish" => Plural::Polish,
            "czech" => Plural::Czech,
            "none" => Plural::None,
            _ => return None,
        })
    }

    pub fn forms(self) -> usize {
        match self {
            Plural::None => 1,
            Plural::OneOther | Plural::French => 2,
            Plural::EastSlavic | Plural::Polish | Plural::Czech => 3,
        }
    }

    pub fn index(self, n: usize) -> usize {
        let (m10, m100) = (n % 10, n % 100);
        let few = (2..=4).contains(&m10) && !(12..=14).contains(&m100);
        match self {
            Plural::None => 0,
            Plural::OneOther => usize::from(n != 1),
            Plural::French => usize::from(n > 1),
            Plural::EastSlavic if m10 == 1 && m100 != 11 => 0,
            Plural::Polish if n == 1 => 0,
            Plural::EastSlavic | Plural::Polish => {
                if few {
                    1
                } else {
                    2
                }
            }
            Plural::Czech => match n {
                1 => 0,
                2..=4 => 1,
                _ => 2,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Noun {
    Host,
    Match,
    File,
    Tunnel,
    Item,
}

pub const NOUNS: &[&str] = &["host", "match", "file", "tunnel", "item"];

impl Noun {
    fn key(self) -> &'static str {
        match self {
            Noun::Host => "host",
            Noun::Match => "match",
            Noun::File => "file",
            Noun::Tunnel => "tunnel",
            Noun::Item => "item",
        }
    }
}

// ------------------------------------------------------------ strings

macro_rules! keys {
    ($($key:ident),* $(,)?) => {
        /// All interface strings of the active language.
        pub struct Strings {
            $(pub $key: &'static str),*
        }

        /// Every key a locale's `[strings]` section may have.
        pub const KEYS: &[&str] = &[$(stringify!($key)),*];

        impl Strings {
            fn build(get: impl Fn(&str) -> &'static str) -> Strings {
                Strings { $($key: get(stringify!($key))),* }
            }
        }
    };
}

keys! {
    top_summary,
    readonly_badge,
    sort_name,
    sort_size,
    sort_date,
    sort_recent,
    sort_frequent,
    hosts_title,
    hosts_title_matches,
    ping_down_short,
    ms_short,
    ping_jump_short,
    no_matches,
    no_hosts,
    sec_pinned,
    sec_ungrouped,
    sec_patterns,
    details_title,
    nothing_selected,
    group_path,
    expand,
    collapse,
    pattern_note,
    aka,
    ping_up,
    ping_down,
    ping_checking,
    ping_proxied,
    ping_unknown,
    shadowed,
    lbl_group,
    lbl_tags,
    lbl_note,
    lbl_last_login,
    lbl_defined_in,
    total,
    options_title,
    none,
    inherited_title,
    ago_never,
    ago_now,
    ago_m,
    ago_h,
    ago_d,
    ago_mo,
    ago_y,
    dur_s,
    dur_m,
    dur_hm,
    h_type,
    h_filter,
    h_move,
    h_connect,
    h_keep_filter,
    h_clear,
    h_field,
    h_tab,
    h_tabs,
    h_next,
    h_save,
    h_cancel,
    h_close,
    h_search,
    h_add,
    h_edit,
    h_del,
    h_pin,
    h_tags,
    h_group,
    h_tunnel,
    h_files,
    h_open,
    h_panel,
    h_mark,
    h_hidden,
    h_sort,
    h_path,
    h_refresh,
    h_rename,
    h_new_folder,
    h_stop,
    h_keys,
    h_help,
    h_quit,
    h_copy,
    h_queue,
    h_answer,
    h_cancel_all,
    h_retry,
    h_clear_done,
    h_replace,
    h_overwrite,
    h_skip,
    h_other_name,
    h_number,
    pick_key_title,
    confirm_title,
    yes,
    no,
    keys_empty,
    public_only,
    keys_title_host,
    keys_title,
    import_title,
    form_edit,
    form_new,
    choice_default,
    files_title,
    tr_direction,
    tr_local,
    tr_remote,
    tr_recursive,
    tr_upload,
    tr_download,
    h_run_scp,
    h_complete,
    h_sftp,
    h_copy_scp,
    h_copy_sshfs,
    log_title,
    no_output,
    no_tunnels,
    tun_up,
    tun_exited,
    tunnels_title,
    configured_forwards,
    help_title,
    sec_navigate,
    sec_hosts,
    sec_organize,
    sec_tools,
    hk_move,
    hk_jump,
    hk_collapse,
    hk_enter,
    hk_search,
    hk_esc,
    hk_mouse_key,
    hk_mouse,
    hk_add,
    hk_edit,
    hk_clone,
    hk_delete,
    hk_import,
    hk_reload,
    hk_check,
    hk_pin,
    hk_tags,
    hk_group,
    hk_note,
    hk_sort,
    hk_theme,
    hk_copy,
    hk_tunnel,
    hk_tunnels,
    hk_files,
    hk_queue,
    hk_keys,
    hk_quit,
    fm_help_title,
    hf_open,
    hf_up,
    hf_panel,
    hf_mark,
    hf_invert,
    hf_filter,
    hf_hidden,
    hf_goto,
    hf_copy,
    hf_queue,
    hf_mkdir,
    hf_rename,
    hf_delete,
    hf_refresh,
    hf_mouse,
    hf_esc,
    fm_connecting,
    fm_login_failed,
    fm_no_answer,
    fm_crashed,
    fm_login_again,
    fm_retry,
    fm_loading,
    fm_marked,
    fm_marks_hidden,
    fm_goto,
    fm_goto_hint,
    fm_mkdir,
    fm_rename,
    fm_working,
    fm_bad_name,
    fm_out_of_sight,
    fm_delete,
    fm_delete_question,
    fm_selected,
    fm_on_host,
    fm_on_this_computer,
    fm_marks_kept,
    fm_uncopied,
    fm_too_small,
    fm_all_hidden,
    fm_more,
    fm_counting,
    fm_deleting,
    fm_stopping,
    fm_deleted,
    fm_report_title,
    fm_stopped,
    fm_copy_no_link,
    fm_copy_not_a_file,
    fm_copy_all_hidden,
    fm_copy_hidden,
    fm_queued,
    fm_logging_in,
    fm_asking,
    fm_rates,
    q_title,
    q_empty,
    q_waiting,
    q_logging_in,
    q_copying,
    q_asking,
    q_done,
    q_skipped,
    q_failed,
    q_cancelled,
    q_skip_user,
    q_skip_link,
    q_skip_broken,
    q_skip_special,
    q_skip_name,
    q_on_host,
    q_on_this_computer,
    q_leftover,
    q_exists,
    q_new,
    q_old,
    q_folder,
    q_no_replace,
    q_in_place,
    q_why_folder,
    q_why_owner,
    q_in_place_warning,
    q_for_all,
    q_cancel_all,
    cp_special_bits,
    cp_not_a_file,
    cp_not_a_folder,
    cp_source_changed,
    cp_temp_changed,
    cp_target_broken,
    cp_target_link,
    cp_target_not_a_file,
    cp_time_not_set,
    cp_mode_not_set,
    cp_needs_login,
    cp_no_free_name,
    cp_too_deep,
    cp_internal,
    st_reload_failed,
    st_tunnel_stopped,
    st_exited,
    st_meta_save,
    confirm_quit,
    confirm_quit_copies,
    confirm_quit_both,
    top_asking,
    st_login_needed,
    st_not_copied,
    st_stopping,
    st_not_stopped,
    st_readonly,
    st_pattern,
    st_select_host,
    confirm_delete,
    st_pinned,
    st_unpinned,
    st_reloaded,
    st_copied,
    fwd_title,
    fwd_hint_example,
    fwd_hint_configured,
    st_nothing_import,
    st_settings_save,
    st_theme,
    st_match_ro,
    err_no_keys,
    err_host_exists,
    err_save_failed,
    st_saved,
    pr_tags_title,
    pr_tags_hint,
    pr_group_title,
    pr_group_hint,
    pr_note_title,
    pr_note_hint,
    st_no_forwards,
    st_tunnel_started,
    st_exists,
    st_deleted,
    st_delete_failed,
    kg_title,
    kg_hint,
    st_copied_pub,
    st_now_uses,
    st_select_space,
    st_imported,
    st_import_failed,
    st_conn_failed,
    st_cmd_failed,
    tab_basic,
    tab_connection,
    tab_forwarding,
    tab_auth,
    tab_advanced,
    fh_host,
    fh_hostname,
    fh_user,
    fh_port,
    fh_identity,
    fh_group,
    fh_tags,
    fh_note,
    fh_proxyjump,
    fh_proxycommand,
    fh_seconds,
    fh_alive_interval,
    fh_alive_count,
    fh_choice,
    fh_control_master,
    fh_control_path,
    fh_control_persist,
    fh_remote_command,
    fh_local_forward,
    fh_remote_forward,
    fh_dynamic_forward,
    fh_identities_only,
    fh_preferred_auth,
    fh_identity_agent,
    fh_certificate,
    fh_known_hosts,
    fh_advanced,
    err_port,
    err_adv_block,
    err_adv_value,
    err_host_required,
    err_host_wildcard,
    warn_include_cycle,
    warn_include_deep,
    err_cannot_read,
}

// ------------------------------------------------------------ locales

#[derive(Debug, Default, Deserialize)]
struct MetaSection {
    #[serde(default)]
    plural: String,
}

#[derive(Debug, Deserialize)]
struct LocaleFile {
    #[serde(default)]
    meta: MetaSection,
    #[serde(default)]
    nouns: HashMap<String, Vec<String>>,
    #[serde(default)]
    strings: HashMap<String, String>,
}

pub struct Locale {
    pub strings: Strings,
    map: HashMap<String, &'static str>,
    plural: Plural,
    nouns: HashMap<String, Vec<&'static str>>,
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

impl Locale {
    /// Parse a locale file. Anything missing or malformed is taken from
    /// `base` (English) and reported as a warning for the translator.
    fn parse(
        code: &str,
        text: &str,
        base: Option<&Locale>,
    ) -> Result<(Locale, Vec<String>), String> {
        let file: LocaleFile = toml::from_str(text).map_err(|e| format!("locale {code}: {e}"))?;
        let mut warnings = Vec::new();
        let plural = Plural::from_name(&file.meta.plural).unwrap_or_else(|| {
            warnings.push(format!(
                "locale {code}: unknown plural rule '{}'",
                file.meta.plural
            ));
            Plural::OneOther
        });

        let mut map = HashMap::new();
        for (k, v) in file.strings {
            if KEYS.contains(&k.as_str()) {
                map.insert(k, leak(v));
            } else {
                warnings.push(format!("locale {code}: unknown key '{k}'"));
            }
        }
        let mut missing = 0;
        for k in KEYS {
            if !map.contains_key(*k) {
                missing += 1;
                let v = base.and_then(|b| b.map.get(*k).copied()).unwrap_or(k);
                map.insert(k.to_string(), v);
            }
        }
        if missing > 0 {
            warnings.push(format!(
                "locale {code}: {missing} string(s) missing, using English"
            ));
        }

        let mut nouns: HashMap<String, Vec<&'static str>> = HashMap::new();
        for (k, forms) in file.nouns {
            if forms.len() == plural.forms() {
                nouns.insert(k, forms.into_iter().map(leak).collect());
            } else {
                warnings.push(format!(
                    "locale {code}: noun '{k}' needs {} form(s) for plural rule, has {}",
                    plural.forms(),
                    forms.len()
                ));
            }
        }
        for n in NOUNS {
            if !nouns.contains_key(*n)
                && !warnings.iter().any(|w| w.contains(&format!("noun '{n}'")))
                && base.is_some()
            {
                warnings.push(format!("locale {code}: noun '{n}' missing, using English"));
            }
        }

        let strings = Strings::build(|k| map[k]);
        let locale = Locale {
            strings,
            map,
            plural,
            nouns,
        };
        Ok((locale, warnings))
    }

    fn english() -> Locale {
        let text = embedded::EMBEDDED
            .iter()
            .find(|(c, _)| *c == FALLBACK)
            .map(|(_, t)| *t)
            .expect("locales/en.toml is embedded");
        Locale::parse(FALLBACK, text, None)
            .expect("locales/en.toml is valid")
            .0
    }
}

static LOCALE: OnceLock<Locale> = OnceLock::new();
static ENGLISH: OnceLock<Locale> = OnceLock::new();

fn english() -> &'static Locale {
    ENGLISH.get_or_init(Locale::english)
}

// The language of this thread while `speaking` runs.
#[cfg(test)]
thread_local!(static SPOKEN: std::cell::Cell<Option<&'static Locale>> = const { std::cell::Cell::new(None) });

/// For tests: runs `act` with the interface of this thread in a bundled language.
#[cfg(test)]
pub fn speaking<T>(code: &str, act: impl FnOnce() -> T) -> T {
    let (_, text) = embedded::EMBEDDED.iter().find(|(c, _)| *c == code).unwrap();
    let (locale, _) = Locale::parse(code, text, Some(english())).unwrap();
    SPOKEN.set(Some(Box::leak(Box::new(locale))));
    let result = act();
    SPOKEN.set(None);
    result
}

/// For tests: the codes of all bundled languages.
#[cfg(test)]
pub fn bundled() -> impl Iterator<Item = &'static str> {
    embedded::EMBEDDED.iter().map(|(code, _)| *code)
}

fn locale() -> &'static Locale {
    #[cfg(test)]
    if let Some(spoken) = SPOKEN.get() {
        return spoken;
    }
    LOCALE.get().unwrap_or_else(english)
}

pub fn t() -> &'static Strings {
    &locale().strings
}

/// "5 hosts" / "5 хостов".
pub fn count(n: usize, noun: Noun) -> String {
    let loc = locale();
    let word = match loc.nouns.get(noun.key()) {
        Some(forms) => forms[loc.plural.index(n)],
        None => {
            let en = english();
            en.nouns
                .get(noun.key())
                .map(|f| f[en.plural.index(n)])
                .unwrap_or("")
        }
    };
    format!("{n} {word}")
}

/// Available locale sources by code: embedded files, overridden or extended
/// by `*.toml` in the user's locales directory.
fn sources(user_dir: Option<&Path>, warnings: &mut Vec<String>) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = embedded::EMBEDDED
        .iter()
        .map(|(c, t)| (c.to_string(), t.to_string()))
        .collect();
    let Some(dir) = user_dir else { return out };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for p in rd.filter_map(Result::ok).map(|e| e.path()) {
        if p.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let Some(code) = p.file_stem().map(|s| s.to_string_lossy().to_lowercase()) else {
            continue;
        };
        match std::fs::read_to_string(&p) {
            Ok(text) => {
                out.insert(code, text);
            }
            Err(e) => warnings.push(format!("{}: {e}", p.display())),
        }
    }
    out
}

/// Pick and load the interface language. `setting` is `auto` or a code.
/// Returns warnings worth showing (broken or incomplete locale files).
pub fn init(setting: &str, user_dir: Option<&Path>) -> Vec<String> {
    let mut warnings = Vec::new();
    let sources = sources(user_dir, &mut warnings);
    let available: Vec<&str> = sources.keys().map(String::as_str).collect();
    let code = resolve(
        setting,
        &available,
        |k| std::env::var(k).ok(),
        sys_locale::get_locale,
    );

    // English may itself be overridden by the user directory.
    let en = match sources.get(FALLBACK) {
        Some(text) if code == FALLBACK => match Locale::parse(FALLBACK, text, Some(english())) {
            Ok((l, w)) => {
                warnings.extend(w);
                Some(l)
            }
            Err(e) => {
                warnings.push(e);
                None
            }
        },
        _ => None,
    };
    let chosen = if code == FALLBACK {
        en
    } else {
        match Locale::parse(&code, &sources[&code], Some(english())) {
            Ok((l, w)) => {
                warnings.extend(w);
                Some(l)
            }
            Err(e) => {
                warnings.push(e);
                None
            }
        }
    };
    if let Some(l) = chosen {
        let _ = LOCALE.set(l);
    }
    warnings
}

// ------------------------------------------------------------ detection

/// Language code of a locale value like `ru_RU.UTF-8`, `pt-BR`, `de`, if a
/// locale file for it exists. `pt_BR` matches `pt_br.toml` first, then `pt`.
pub fn from_code(s: &str, available: &[&str]) -> Option<String> {
    let s = s
        .trim()
        .split(['.', '@'])
        .next()?
        .replace('-', "_")
        .to_lowercase();
    if s.is_empty() {
        return None;
    }
    let lang = s.split('_').next().unwrap_or(&s).to_string();
    [s, lang]
        .into_iter()
        .find(|c| available.contains(&c.as_str()))
}

/// Choose a language code. An explicit setting wins; `auto` looks at the
/// environment gettext-style, then the OS locale; English otherwise.
pub fn resolve(
    setting: &str,
    available: &[&str],
    env: impl Fn(&str) -> Option<String>,
    os: impl FnOnce() -> Option<String>,
) -> String {
    let fallback = || FALLBACK.to_string();
    match setting.trim() {
        "" | "auto" => {}
        s => return from_code(s, available).unwrap_or_else(fallback),
    }
    let var = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    let posix = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| var(k));
    let is_c = posix
        .as_deref()
        .is_some_and(|v| v == "C" || v == "POSIX" || v.starts_with("C."));
    // gettext ignores LANGUAGE when the locale is C/POSIX.
    if !is_c && let Some(list) = var("LANGUAGE") {
        return list
            .split(':')
            .find_map(|c| from_code(c, available))
            .unwrap_or_else(fallback);
    }
    if let Some(v) = posix {
        return from_code(&v, available).unwrap_or_else(fallback);
    }
    os().and_then(|v| from_code(&v, available))
        .unwrap_or_else(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AVAILABLE: &[&str] = &["en", "pt_br", "ru"];

    fn pick(pairs: &[(&str, &str)], os: Option<&str>) -> String {
        let env: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        resolve(
            "auto",
            AVAILABLE,
            move |k| env.iter().find(|(n, _)| n == k).map(|(_, x)| x.clone()),
            || os.map(str::to_string),
        )
    }

    #[test]
    fn matches_locale_codes() {
        assert_eq!(from_code("ru_RU.UTF-8", AVAILABLE).as_deref(), Some("ru"));
        assert_eq!(from_code("RU", AVAILABLE).as_deref(), Some("ru"));
        assert_eq!(from_code("pt-BR", AVAILABLE).as_deref(), Some("pt_br"));
        assert_eq!(from_code("pt_PT", AVAILABLE), None);
        assert_eq!(from_code("de_DE.UTF-8", AVAILABLE), None);
        assert_eq!(from_code("C", AVAILABLE), None);
    }

    #[test]
    fn picks_like_gettext() {
        assert_eq!(pick(&[("LANG", "ru_RU.UTF-8")], None), "ru");
        assert_eq!(pick(&[("LANG", "de_DE.UTF-8")], Some("ru")), "en");
        assert_eq!(pick(&[("LANG", "C")], None), "en");
        assert_eq!(pick(&[("LANG", "ru_RU"), ("LC_ALL", "en_US")], None), "en");
        assert_eq!(
            pick(&[("LANG", "en_US"), ("LC_MESSAGES", "ru_RU")], None),
            "ru"
        );
        assert_eq!(
            pick(&[("LANGUAGE", "de:ru"), ("LANG", "de_DE")], None),
            "ru"
        );
        assert_eq!(pick(&[("LANGUAGE", "ru"), ("LC_ALL", "C")], None), "en");
        assert_eq!(pick(&[("LANG", "")], Some("ru-RU")), "ru");
        assert_eq!(pick(&[], None), "en");
        let none = |_: &str| None;
        assert_eq!(resolve("ru", AVAILABLE, none, || None), "ru");
        assert_eq!(resolve("fr", AVAILABLE, none, || None), "en");
    }

    #[test]
    fn plural_rules() {
        let ns = [0, 1, 2, 4, 5, 11, 12, 14, 21, 22, 25, 101, 111];
        let idx = |p: Plural| ns.iter().map(|&n| p.index(n)).collect::<Vec<_>>();
        assert_eq!(
            idx(Plural::EastSlavic),
            [2, 0, 1, 1, 2, 2, 2, 2, 0, 1, 2, 0, 2]
        );
        assert_eq!(idx(Plural::Polish), [2, 0, 1, 1, 2, 2, 2, 2, 2, 1, 2, 2, 2]);
        assert_eq!(
            idx(Plural::OneOther),
            [1, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]
        );
        assert_eq!(idx(Plural::French), [0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]);
    }

    /// Every bundled locale must parse cleanly, use only known keys, keep the
    /// English placeholders and have all nouns. English must be complete.
    #[test]
    fn bundled_locales_are_complete() {
        let en = Locale::english();
        assert!(embedded::EMBEDDED.len() >= 2);
        for (code, text) in embedded::EMBEDDED {
            let base = if *code == FALLBACK { None } else { Some(&en) };
            let (loc, warnings) = Locale::parse(code, text, base).unwrap();
            assert!(warnings.is_empty(), "{code}: {warnings:?}");
            for k in KEYS {
                let (a, b) = (en.map[*k], loc.map[*k]);
                assert!(
                    !b.trim().is_empty() || a.trim().is_empty(),
                    "{code}.{k} is empty"
                );
                assert_eq!(
                    a.matches("{}").count(),
                    b.matches("{}").count(),
                    "{code}.{k}: placeholders"
                );
            }
            for n in NOUNS {
                assert!(loc.nouns.contains_key(*n), "{code}: noun {n} missing");
            }
        }
    }

    /// The texts about a target are put together from two.
    #[test]
    fn sentences_about_a_target() {
        let en = Locale::english();
        for (code, text) in embedded::EMBEDDED {
            let (loc, _) = Locale::parse(code, text, Some(&en)).unwrap();
            let s = &loc.strings;
            // The path has a line of its own in the window of the queue.
            for text in [s.q_leftover, s.st_not_stopped] {
                assert!(text.ends_with("{}"), "{code}: {text}");
            }
            let place = fill(s.q_on_host, &[&"web-1"]);
            let texts = [
                fill(s.q_exists, &[&"a.txt", &place]),
                fill(s.q_in_place, &[&"a.txt", &s.q_on_this_computer]),
                fill(s.q_leftover, &[&place, &"/x.part"]),
            ];
            let expected = match *code {
                "ja" => [
                    "a.txt は web-1 にすでに存在します",
                    "a.txt（このコンピューター）は置き換えできず、上書きのみ可能です",
                    "一時ファイルが web-1 に残っている可能性があります: /x.part",
                ],
                "de" => [
                    "a.txt existiert bereits auf web-1",
                    "a.txt auf diesem Computer kann nicht ersetzt, nur überschrieben werden",
                    "Eine temporäre Datei könnte auf web-1 übrig sein: /x.part",
                ],
                _ => continue,
            };
            assert_eq!(texts, expected, "{code}");
        }
    }

    #[test]
    fn incomplete_locale_falls_back_to_english() {
        let en = Locale::english();
        let text = "[meta]\nplural = \"none\"\n[nouns]\nhost = [\"台\"]\n[strings]\nh_add = \"添加\"\nbogus = \"x\"\n";
        let (loc, warnings) = Locale::parse("zh", text, Some(&en)).unwrap();
        assert_eq!(loc.strings.h_add, "添加");
        assert_eq!(loc.strings.h_quit, en.strings.h_quit);
        assert!(warnings.iter().any(|w| w.contains("unknown key 'bogus'")));
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("missing, using English"))
        );
    }

    #[test]
    fn fills_templates() {
        assert_eq!(fill("Saved {} → {}", &[&"a", &1]), "Saved a → 1");
        assert_eq!(fill("no args", &[]), "no args");
    }
}
