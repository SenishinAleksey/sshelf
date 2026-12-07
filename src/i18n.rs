//! Interface translations. The language comes from the system locale
//! (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, `LANG`, then the OS setting) and
//! falls back to English for anything unsupported.
//!
//! Every string lives in one table below: a missing translation is a
//! compile error. Templates use `{}` placeholders filled in order by `tr!`.

use std::fmt::Display;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Ru,
}

static LANG: OnceLock<Lang> = OnceLock::new();

pub fn init(lang: Lang) {
    let _ = LANG.set(lang);
}

pub fn lang() -> Lang {
    LANG.get().copied().unwrap_or(Lang::En)
}

pub fn t() -> &'static Strings {
    match lang() {
        Lang::En => &EN,
        Lang::Ru => &RU,
    }
}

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

// ------------------------------------------------------------ detection

/// Language of a locale value like `ru_RU.UTF-8`, `ru-RU`, `ru`.
pub fn from_code(s: &str) -> Option<Lang> {
    let code = s
        .trim()
        .split(['_', '-', '.', '@'])
        .next()?
        .to_ascii_lowercase();
    match code.as_str() {
        "en" => Some(Lang::En),
        "ru" => Some(Lang::Ru),
        _ => None,
    }
}

/// Decide from locale environment variables, gettext-style. `None` means
/// no variable is set (so the OS setting should be asked); a set but
/// unsupported locale gives English.
pub fn pick(get: impl Fn(&str) -> Option<String>) -> Option<Lang> {
    let var = |k: &str| get(k).filter(|v| !v.trim().is_empty());
    let posix = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| var(k));
    let is_c = posix
        .as_deref()
        .is_some_and(|v| v == "C" || v == "POSIX" || v.starts_with("C."));
    // gettext ignores LANGUAGE when the locale is C/POSIX.
    if !is_c && let Some(list) = var("LANGUAGE") {
        return Some(list.split(':').find_map(from_code).unwrap_or(Lang::En));
    }
    posix.map(|v| from_code(&v).unwrap_or(Lang::En))
}

pub fn detect() -> Lang {
    pick(|k| std::env::var(k).ok())
        .or_else(|| sys_locale::get_locale().map(|l| from_code(&l).unwrap_or(Lang::En)))
        .unwrap_or(Lang::En)
}

/// `auto` (or empty) detects; `en`/`ru` force a language.
pub fn resolve(setting: &str) -> Lang {
    match setting.trim() {
        "" | "auto" => detect(),
        s => from_code(s).unwrap_or(Lang::En),
    }
}

// ------------------------------------------------------------ plurals

#[derive(Debug, Clone, Copy)]
pub enum Noun {
    Host,
    Match,
    File,
    Tunnel,
}

/// 0 = one, 1 = few, 2 = many.
fn ru_form(n: usize) -> usize {
    let (m10, m100) = (n % 10, n % 100);
    if m10 == 1 && m100 != 11 {
        0
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        1
    } else {
        2
    }
}

/// "5 hosts" / "5 хостов".
pub fn count(n: usize, noun: Noun) -> String {
    let (en, ru): ([&str; 2], [&str; 3]) = match noun {
        Noun::Host => (["host", "hosts"], ["хост", "хоста", "хостов"]),
        Noun::Match => (
            ["match", "matches"],
            ["совпадение", "совпадения", "совпадений"],
        ),
        Noun::File => (["file", "files"], ["файл", "файла", "файлов"]),
        Noun::Tunnel => (["tunnel", "tunnels"], ["туннель", "туннеля", "туннелей"]),
    };
    let word = match lang() {
        Lang::En => en[usize::from(n != 1)],
        Lang::Ru => ru[ru_form(n)],
    };
    format!("{n} {word}")
}

// ------------------------------------------------------------ strings

macro_rules! strings {
    ($($key:ident : $en:literal | $ru:literal),* $(,)?) => {
        pub struct Strings {
            $(pub $key: &'static str),*
        }
        pub const EN: Strings = Strings { $($key: $en),* };
        pub const RU: Strings = Strings { $($key: $ru),* };
        #[cfg(test)]
        impl Strings {
            pub fn all(&self) -> Vec<(&'static str, &'static str)> {
                vec![$((stringify!($key), self.$key)),*]
            }
        }
    };
}

strings! {
    // top bar
    top_summary: " · {} · sort {} {}" | " · {} · сортировка: {} {}",
    readonly_badge: " READ-ONLY " | " ТОЛЬКО ЧТЕНИЕ ",
    sort_name: "name" | "имя",
    sort_recent: "recent" | "недавние",
    sort_frequent: "frequent" | "частые",

    // host list
    hosts_title: " Hosts " | " Хосты ",
    hosts_title_matches: " Hosts · {} " | " Хосты · {} ",
    ping_down_short: "down" | "нет",
    ms_short: "{}ms" | "{} мс",
    ping_jump_short: "jump" | "jump",
    no_matches: "No matches" | "Ничего не найдено",
    no_hosts: "No hosts yet — press a to add one, i to import from known_hosts"
        | "Хостов пока нет — a добавить, i импортировать из known_hosts",
    sec_pinned: "Pinned" | "Закреплённые",
    sec_ungrouped: "Ungrouped" | "Без группы",
    sec_patterns: "Patterns & Match" | "Шаблоны и Match",

    // details pane
    details_title: " Details " | " Подробности ",
    nothing_selected: "Nothing selected" | "Ничего не выбрано",
    group_path: "Group path" | "Путь группы",
    expand: " expand" | " развернуть",
    collapse: " collapse" | " свернуть",
    pattern_note: "Settings here apply to every host that matches."
        | "Эти настройки применяются ко всем подходящим хостам.",
    aka: "  aka {}" | "  также {}",
    ping_up: "● reachable · {} ms" | "● доступен · {} мс",
    ping_down: "● unreachable · {}" | "● недоступен · {}",
    ping_checking: "◌ checking…" | "◌ проверка…",
    ping_proxied: "◆ behind a jump host · g to test through it"
        | "◆ за jump-хостом · g — проверить через него",
    ping_unknown: "○ not checked · g to check" | "○ не проверялся · g — проверить",
    shadowed: "⚠ '{}' is defined earlier ({}:{}); ssh uses that one first"
        | "⚠ '{}' уже определён выше ({}:{}); ssh использует тот",
    lbl_group: "Group" | "Группа",
    lbl_tags: "Tags" | "Теги",
    lbl_note: "Note" | "Заметка",
    lbl_last_login: "Last login" | "Последний вход",
    lbl_defined_in: "Defined in" | "Где задан",
    total: " · {} total" | " · всего {}",
    options_title: "Options" | "Опции",
    none: "  (none)" | "  (нет)",
    inherited_title: "Inherited (Host * / patterns / Match)"
        | "Унаследовано (Host * / шаблоны / Match)",

    // relative time
    ago_never: "never" | "никогда",
    ago_now: "just now" | "только что",
    ago_m: "{}m ago" | "{} мин назад",
    ago_h: "{}h ago" | "{} ч назад",
    ago_d: "{}d ago" | "{} дн. назад",
    ago_mo: "{}mo ago" | "{} мес. назад",
    ago_y: "{}y ago" | "{} г. назад",
    dur_s: "{}s" | "{} с",
    dur_m: "{}m" | "{} мин",
    dur_hm: "{}h{}m" | "{} ч {} мин",

    // hint bar
    h_type: "type" | "ввод",
    h_filter: "filter" | "фильтр",
    h_move: "move" | "выбор",
    h_connect: "connect" | "войти",
    h_keep_filter: "keep filter" | "оставить фильтр",
    h_clear: "clear" | "сбросить",
    h_field: "field" | "поле",
    h_tab: "tab" | "вкладка",
    h_tabs: "tabs" | "вкладки",
    h_next: "next" | "далее",
    h_save: "save" | "сохранить",
    h_cancel: "cancel" | "отмена",
    h_close: "close" | "закрыть",
    h_search: "search" | "поиск",
    h_add: "add" | "добавить",
    h_edit: "edit" | "правка",
    h_del: "del" | "удалить",
    h_pin: "pin" | "закреп.",
    h_tags: "tags" | "теги",
    h_group: "group" | "группа",
    h_tunnel: "tunnel" | "туннель",
    h_files: "files" | "файлы",
    h_keys: "keys" | "ключи",
    h_help: "help" | "справка",
    h_quit: "quit" | "выход",

    // dialogs
    pick_key_title: "Pick a key · Enter adds it" | "Выбор ключа · Enter — добавить",
    confirm_title: "Confirm" | "Подтверждение",
    yes: " yes   " | " да   ",
    no: " no" | " нет",
    keys_empty: "No keys in ~/.ssh yet. Press n to generate one."
        | "В ~/.ssh пока нет ключей. n — создать.",
    public_only: "  (public only)" | "  (только публичный)",
    keys_title_host: "SSH keys · Enter copy-id to {} · i use for {} · c copy pub · n new"
        | "SSH-ключи · Enter copy-id на {} · i для {} · c копировать pub · n новый",
    keys_title: "SSH keys · c copy pub · n new" | "SSH-ключи · c копировать pub · n новый",
    import_title: "Import from known_hosts · Space select · a all · Enter import"
        | "Импорт из known_hosts · Пробел — отметить · a — все · Enter — импорт",
    form_edit: "Edit {}" | "Изменить {}",
    form_new: "New host" | "Новый хост",
    choice_default: "(default)" | "(по умолчанию)",
    files_title: "Files · {}" | "Файлы · {}",
    tr_direction: "Direction" | "Направление",
    tr_local: "Local" | "Локально",
    tr_remote: "Remote" | "На сервере",
    tr_recursive: "Recursive" | "Рекурсивно",
    tr_upload: "‹ upload: local → remote ›" | "‹ загрузить: локально → сервер ›",
    tr_download: "‹ download: remote → local ›" | "‹ скачать: сервер → локально ›",
    h_run_scp: "run scp" | "запустить scp",
    h_complete: "complete path" | "дополнить путь",
    h_sftp: "sftp shell" | "сессия sftp",
    h_copy_scp: "copy scp cmd" | "копировать scp",
    h_copy_sshfs: "copy sshfs mount cmd" | "копировать монтирование sshfs",
    log_title: "Log · {} · {}" | "Лог · {} · {}",
    no_output: "(no output)" | "(вывода нет)",
    no_tunnels: "No tunnels. Select a host and press f to start one."
        | "Туннелей нет. Выберите хост и нажмите f.",
    tun_up: "up {}" | "работает {}",
    tun_exited: "exited {}" | "завершён {}",
    tunnels_title: "Tunnels · Enter log · x stop/remove · Esc close"
        | "Туннели · Enter — лог · x — остановить/убрать · Esc — закрыть",
    configured_forwards: "configured forwards" | "пробросы из конфига",

    // help
    help_title: "Help · Esc to close" | "Справка · Esc — закрыть",
    sec_navigate: "Navigate" | "Навигация",
    sec_hosts: "Hosts" | "Хосты",
    sec_organize: "Organize" | "Порядок",
    sec_tools: "Tools" | "Инструменты",
    hk_move: "move" | "перемещение",
    hk_jump: "jump" | "прыжок по списку",
    hk_collapse: "collapse / expand group" | "свернуть / развернуть группу",
    hk_enter: "connect / toggle group" | "подключиться / группа",
    hk_search: "fuzzy search, Enter connects" | "поиск, Enter — подключиться",
    hk_esc: "clear search" | "сбросить поиск",
    hk_mouse_key: "mouse" | "мышь",
    hk_mouse: "click select, double-click connect" | "клик — выбор, двойной — вход",
    hk_add: "add host" | "добавить хост",
    hk_edit: "edit host" | "изменить хост",
    hk_clone: "clone host" | "клонировать хост",
    hk_delete: "delete host (backup kept)" | "удалить хост (с бэкапом)",
    hk_import: "import from known_hosts" | "импорт из known_hosts",
    hk_reload: "reload config & re-check" | "перечитать конфиг, проверить",
    hk_check: "check reachability, even via jump" | "проверить доступность",
    hk_pin: "pin / unpin" | "закрепить / открепить",
    hk_tags: "edit tags" | "теги",
    hk_group: "move to group (a/b nests)" | "в группу (a/b — вложенная)",
    hk_note: "edit note" | "заметка",
    hk_sort: "sort field / reverse" | "сортировка / обратный порядок",
    hk_theme: "next theme" | "следующая тема",
    hk_copy: "copy ssh command" | "копировать команду ssh",
    hk_tunnel: "start tunnel (port forward)" | "туннель (проброс портов)",
    hk_tunnels: "tunnels panel" | "панель туннелей",
    hk_keys: "keys: copy-id, generate, assign" | "ключи: copy-id, создать, выбрать",
    hk_quit: "quit" | "выход",

    // status messages
    st_reload_failed: "Reload failed: {}" | "Не удалось перечитать конфиг: {}",
    st_tunnel_stopped: "Tunnel to {} stopped: {}" | "Туннель к {} остановлен: {}",
    st_exited: "exited" | "процесс завершился",
    st_meta_save: "Cannot save metadata: {}" | "Не удалось сохранить метаданные: {}",
    confirm_quit: "Tunnels running: {}. Quit and stop them?"
        | "Работает туннелей: {}. Выйти и остановить их?",
    st_readonly: "Read-only mode: ssh_config is not modified"
        | "Режим только чтения: ssh_config не изменяется",
    st_pattern: "This entry is a pattern, not a host" | "Это шаблон, а не хост",
    st_select_host: "Select a host first" | "Сначала выберите хост",
    confirm_delete: "Delete '{}' from {}?" | "Удалить '{}' из {}?",
    st_pinned: "Pinned {}" | "{} закреплён",
    st_unpinned: "Unpinned {}" | "{} откреплён",
    st_reloaded: "Reloaded config, checking hosts…" | "Конфиг перечитан, проверяю хосты…",
    st_copied: "Copied `{}` ({})" | "Скопировано `{}` ({})",
    fwd_title: "Start tunnel via {}" | "Туннель через {}",
    fwd_hint_example: "e.g. L 8080:localhost:80 · R 9000:localhost:9000 · D 1080"
        | "напр. L 8080:localhost:80 · R 9000:localhost:9000 · D 1080",
    fwd_hint_configured: "Empty = configured forwards: {}" | "Пусто — пробросы из конфига: {}",
    st_nothing_import: "Nothing new to import from ~/.ssh/known_hosts"
        | "В ~/.ssh/known_hosts нет новых хостов",
    st_settings_save: "Cannot save settings: {}" | "Не удалось сохранить настройки: {}",
    st_theme: "Theme: {}" | "Тема: {}",
    st_match_ro: "Match blocks are shown read-only; edit them in the file"
        | "Блоки Match только для просмотра — правьте их в файле",
    err_no_keys: "No keys found in ~/.ssh" | "В ~/.ssh нет ключей",
    err_host_exists: "A host named '{}' already exists" | "Хост '{}' уже существует",
    err_save_failed: "Save failed: {}" | "Не удалось сохранить: {}",
    st_saved: "Saved {} → {}" | "Сохранено: {} → {}",
    pr_tags_title: "Tags for {}" | "Теги для {}",
    pr_tags_hint: "Comma separated" | "Через запятую",
    pr_group_title: "Group for {}" | "Группа для {}",
    pr_group_hint: "Nested with '/', empty = ungrouped · Tab completes"
        | "Вложенность через '/', пусто — без группы · Tab дополняет",
    pr_note_title: "Note for {}" | "Заметка для {}",
    pr_note_hint: "Free text" | "Произвольный текст",
    st_no_forwards: "{} has no configured forwards; enter one"
        | "У {} нет пробросов в конфиге — введите свой",
    st_tunnel_started: "Tunnel started via {} · F to manage"
        | "Туннель через {} запущен · F — управление",
    st_exists: "{} already exists" | "{} уже существует",
    st_deleted: "Deleted {} (backup kept)" | "{} удалён (бэкап сохранён)",
    st_delete_failed: "Delete failed: {}" | "Не удалось удалить: {}",
    kg_title: "Generate ed25519 key" | "Создать ключ ed25519",
    kg_hint: "File name in ~/.ssh (or a full path) · ssh-keygen will ask for a passphrase"
        | "Имя файла в ~/.ssh (или полный путь) · ssh-keygen спросит парольную фразу",
    st_copied_pub: "Copied public key {} ({})" | "Публичный ключ {} скопирован ({})",
    st_now_uses: "{} now uses {}" | "{} теперь использует {}",
    st_select_space: "Select hosts with Space first" | "Сначала отметьте хосты пробелом",
    st_imported: "Imported {}" | "Импортировано: {}",
    st_import_failed: "Import failed: {}" | "Импорт не удался: {}",
    st_conn_failed: "{}: connection failed (exit 255)" | "{}: не удалось подключиться (код 255)",
    st_cmd_failed: "{} failed" | "{}: ошибка",

    // form
    tab_basic: "Basic" | "Основное",
    tab_connection: "Connection" | "Соединение",
    tab_forwarding: "Forwarding" | "Пробросы",
    tab_auth: "Auth" | "Вход",
    tab_advanced: "Advanced" | "Дополнительно",
    fh_host: "Alias(es) to connect with, space separated: web web.prod"
        | "Имя (имена) для подключения через пробел: web web.prod",
    fh_hostname: "Real host name or IP address" | "Настоящее имя хоста или IP-адрес",
    fh_user: "Remote user name (anything ssh accepts, e.g. user@domain)"
        | "Пользователь на сервере (всё, что принимает ssh, напр. user@domain)",
    fh_port: "Default 22" | "По умолчанию 22",
    fh_identity: "One key path per line · Ctrl+O to pick from ~/.ssh"
        | "Путь к ключу, по одному в строке · Ctrl+O — выбрать из ~/.ssh",
    fh_group: "Folder in the host tree, nested with '/': work/prod"
        | "Папка в дереве хостов, вложенность через '/': work/prod",
    fh_tags: "Comma separated: db, eu, critical" | "Через запятую: db, eu, critical",
    fh_note: "Free text shown in the details pane" | "Произвольный текст для карточки хоста",
    fh_proxyjump: "Jump host(s): bastion or user@bastion:22,other"
        | "Промежуточные хосты: bastion или user@bastion:22,other",
    fh_proxycommand: "Command used to connect, kept verbatim"
        | "Команда для подключения, сохраняется как есть",
    fh_seconds: "Seconds" | "Секунды",
    fh_alive_interval: "Seconds between keepalives" | "Секунды между keepalive",
    fh_alive_count: "Missed keepalives before disconnect"
        | "Пропущенных keepalive до разрыва",
    fh_choice: "←/→ to change" | "←/→ — изменить",
    fh_control_master: "Connection sharing" | "Общее соединение",
    fh_control_path: "e.g. ~/.ssh/cm-%r@%h:%p" | "напр. ~/.ssh/cm-%r@%h:%p",
    fh_control_persist: "e.g. 10m or yes" | "напр. 10m или yes",
    fh_remote_command: "Command run on the server after login"
        | "Команда, выполняемая на сервере после входа",
    fh_local_forward: "One per line: 8080 localhost:80" | "По одному в строке: 8080 localhost:80",
    fh_remote_forward: "One per line: 9000 localhost:9000"
        | "По одному в строке: 9000 localhost:9000",
    fh_dynamic_forward: "One per line: 1080" | "По одному в строке: 1080",
    fh_identities_only: "Only use the IdentityFile keys" | "Использовать только ключи из IdentityFile",
    fh_preferred_auth: "e.g. publickey,password" | "напр. publickey,password",
    fh_identity_agent: "Agent socket path or SSH_AUTH_SOCK" | "Путь к сокету агента или SSH_AUTH_SOCK",
    fh_certificate: "One per line · Ctrl+O to pick" | "По одному в строке · Ctrl+O — выбрать",
    fh_known_hosts: "Path(s), space separated" | "Путь (пути) через пробел",
    fh_advanced: "Any other ssh_config option, one 'Key value' per line"
        | "Любые другие опции ssh_config, по одной «Ключ значение» в строке",
    err_port: "Port must be a number, got '{}'" | "Port должен быть числом, а не '{}'",
    err_adv_block: "Advanced line {}: '{}' starts a new block and is not allowed here"
        | "Дополнительно, строка {}: '{}' начинает новый блок, здесь нельзя",
    err_adv_value: "Advanced line {}: '{}' has no value"
        | "Дополнительно, строка {}: у '{}' нет значения",
    err_host_required: "Host is required" | "Укажите Host",
    err_host_wildcard: "Host needs at least one name without wildcards"
        | "В Host нужно хотя бы одно имя без * и ?",

    // config loading
    warn_include_cycle: "Include cycle skipped: {}" | "Пропущен циклический Include: {}",
    warn_include_deep: "Include too deep: {}" | "Слишком глубокая вложенность Include: {}",
    err_cannot_read: "cannot read {}: {}" | "не удалось прочитать {}: {}",
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let v: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| v.iter().find(|(n, _)| n == k).map(|(_, x)| x.clone())
    }

    #[test]
    fn parses_locale_codes() {
        assert_eq!(from_code("ru_RU.UTF-8"), Some(Lang::Ru));
        assert_eq!(from_code("ru-RU"), Some(Lang::Ru));
        assert_eq!(from_code("RU"), Some(Lang::Ru));
        assert_eq!(from_code("en_US"), Some(Lang::En));
        assert_eq!(from_code("de_DE.UTF-8"), None);
        assert_eq!(from_code("C"), None);
    }

    #[test]
    fn picks_like_gettext() {
        assert_eq!(pick(env(&[("LANG", "ru_RU.UTF-8")])), Some(Lang::Ru));
        assert_eq!(pick(env(&[("LANG", "de_DE.UTF-8")])), Some(Lang::En));
        assert_eq!(pick(env(&[("LANG", "C")])), Some(Lang::En));
        assert_eq!(
            pick(env(&[("LANG", "ru_RU"), ("LC_ALL", "en_US")])),
            Some(Lang::En)
        );
        assert_eq!(
            pick(env(&[("LANG", "en_US"), ("LC_MESSAGES", "ru_RU")])),
            Some(Lang::Ru)
        );
        assert_eq!(
            pick(env(&[("LANGUAGE", "de:ru"), ("LANG", "de_DE")])),
            Some(Lang::Ru)
        );
        assert_eq!(
            pick(env(&[("LANGUAGE", "ru"), ("LC_ALL", "C")])),
            Some(Lang::En)
        );
        assert_eq!(pick(env(&[("LANG", "")])), None);
        assert_eq!(pick(env(&[])), None);
        assert_eq!(resolve("ru"), Lang::Ru);
        assert_eq!(resolve("en"), Lang::En);
        assert_eq!(resolve("fr"), Lang::En);
    }

    #[test]
    fn russian_plural_forms() {
        let forms: Vec<usize> = [1, 2, 4, 5, 11, 12, 14, 21, 22, 25, 101, 111]
            .iter()
            .map(|&n| ru_form(n))
            .collect();
        assert_eq!(forms, [0, 1, 1, 2, 2, 2, 2, 0, 1, 2, 0, 2]);
    }

    #[test]
    fn translations_are_complete() {
        for ((key, en), (_, ru)) in EN.all().into_iter().zip(RU.all()) {
            assert!(!ru.trim().is_empty(), "{key}: empty translation");
            assert_eq!(
                en.matches("{}").count(),
                ru.matches("{}").count(),
                "{key}: placeholders differ"
            );
        }
    }

    #[test]
    fn fills_templates() {
        assert_eq!(fill("Saved {} → {}", &[&"a", &1]), "Saved a → 1");
        assert_eq!(fill("no args", &[]), "no args");
    }
}
