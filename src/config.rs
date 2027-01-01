use crate::i18n::Language;
use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TrustedNetwork {
    pub id: String,
    pub name: String,
}

/// Covers every program in a folder and its subfolders whose file name, or a subfolder on the way to it, matches.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FolderRule {
    pub folder: PathBuf,
    /// Regular expression, as `NameFilter` reads it. An empty one covers the whole folder.
    #[serde(default)]
    pub pattern: String,
    /// Whether names of subfolders count too, so that an app's helpers are covered by the name of its folder.
    /// Off for rules saved before this existed: they keep covering what they did.
    #[serde(default)]
    pub match_subfolders: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub apps: Vec<PathBuf>,
    /// Display names of the protected apps, keyed by path text, remembered when an app is added. Versions of one
    /// program installed in different folders share a name, so they are listed and toggled together.
    pub app_names: BTreeMap<String, String>,
    pub folders: Vec<FolderRule>,
    /// Domains made unreachable from every app, except VPN clients, while protection is blocking.
    pub sites: Vec<String>,
    /// Regular expressions; a domain matching any of them is neither offered by the site search nor blocked.
    pub site_filters: Vec<String>,
    pub trusted: Vec<TrustedNetwork>,
    pub tun_enabled: bool,
    /// Adapter aliases counted as the VPN tunnel. Other tunnels (e.g. Tailscale) must not satisfy the check.
    pub tun_adapters: Vec<String>,
    pub proxy_enabled: bool,
    /// Off by default because the check contacts a third-party service.
    pub server_check: bool,
    /// Shows the VPN's public address and its country. Asked only through the VPN.
    pub ip_info: bool,
    /// Public addresses of the VPN servers the protected traffic may leave through.
    pub allowed_servers: Vec<IpAddr>,
    /// User-given names, keyed by address text. Separate from `allowed_servers` so that existing settings keep loading.
    pub server_names: BTreeMap<String, String>,
    pub autostart: bool,
    pub notifications: bool,
    pub overlay: bool,
    pub update_check: bool,
    /// `None` follows the Windows display language.
    pub language: Option<Language>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            apps: Vec::new(),
            app_names: BTreeMap::new(),
            folders: Vec::new(),
            sites: Vec::new(),
            site_filters: Vec::new(),
            trusted: Vec::new(),
            tun_enabled: true,
            tun_adapters: vec!["throne-tun".into()],
            proxy_enabled: true,
            server_check: false,
            ip_info: true,
            allowed_servers: Vec::new(),
            server_names: BTreeMap::new(),
            autostart: false,
            notifications: true,
            overlay: true,
            update_check: true,
            language: None,
        }
    }
}

impl Config {
    pub fn can_enable(&self) -> bool {
        self.has_targets()
            && !self.trusted.is_empty()
            && (self.tun_enabled || self.proxy_enabled)
            && (!self.server_check || !self.allowed_servers.is_empty())
    }

    /// Whether there is anything for protection to cut off.
    pub fn has_targets(&self) -> bool {
        !self.apps.is_empty() || !self.folders.is_empty() || !self.sites.is_empty()
    }

    pub fn server_name(&self, address: IpAddr) -> Option<&str> {
        self.server_names.get(&address.to_string()).map(String::as_str)
    }

    pub fn app_name(&self, path: &Path) -> Option<&str> {
        self.app_names.get(&path.to_string_lossy().into_owned()).map(String::as_str)
    }

    /// Protected paths that belong to the program with this display name.
    pub fn paths_named(&self, name: &str) -> Vec<PathBuf> {
        self.apps.iter().filter(|path| self.app_name(path).is_some_and(|known| same_name(known, name))).cloned().collect()
    }

    /// Adds a program under its display name. A copy of the same program whose file is gone, such as the folder of
    /// a version that has since been updated, is replaced instead of being listed next to it.
    pub fn add_app(&mut self, path: PathBuf, name: &str) {
        let stale: Vec<PathBuf> = self.paths_named(name).into_iter().filter(|old| *old != path && !old.exists()).collect();
        self.remove_apps(&stale);
        if !self.apps.contains(&path) {
            self.apps.push(path.clone());
        }
        self.app_names.insert(path.to_string_lossy().into_owned(), name.to_owned());
    }

    pub fn remove_apps(&mut self, paths: &[PathBuf]) {
        self.apps.retain(|app| !paths.contains(app));
        for path in paths {
            self.app_names.remove(&path.to_string_lossy().into_owned());
        }
    }

    pub fn load() -> Self {
        std::fs::read(path())
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_vec_pretty(self)?)
    }
}

fn path() -> PathBuf {
    data_path("config.json")
}

pub fn data_path(file: &str) -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| ".".into());
    base.join("KillSwitch").join(file)
}

fn compile_filters<'a>(patterns: impl IntoIterator<Item = &'a String>) -> Result<RegexSet, regex::Error> {
    RegexSetBuilder::new(patterns).case_insensitive(true).build()
}

pub fn is_valid_filter(pattern: &str) -> bool {
    !pattern.is_empty() && compile_filters([&pattern.to_owned()]).is_ok()
}

/// Compiled form of `Config::site_filters`, rebuilt only when the patterns change.
#[derive(Default)]
pub struct HostFilter {
    patterns: Vec<String>,
    compiled: Option<RegexSet>,
}

impl HostFilter {
    pub fn update(&mut self, patterns: &[String]) {
        if self.patterns != patterns {
            self.patterns = patterns.to_vec();
            // Settings edited by hand may hold a broken pattern; it must not disable the others.
            self.compiled = compile_filters(patterns.iter().filter(|pattern| is_valid_filter(pattern))).ok();
        }
    }

    pub fn excludes(&self, host: &str) -> bool {
        self.compiled.as_ref().is_some_and(|set| set.is_match(host))
    }
}

/// Compiled form of `FolderRule::pattern`. Letter case is ignored, and a plain word matches anywhere in the name.
pub struct NameFilter(Regex);

impl NameFilter {
    /// `None` when the pattern isn't a valid regular expression.
    pub fn new(pattern: &str) -> Option<Self> {
        RegexBuilder::new(pattern).case_insensitive(true).build().ok().map(Self)
    }

    /// Tried on the name without `.exe`, so that `^chrome$` works, then on the full name, so that `chrome\.exe` does too.
    /// A match lying entirely in the extension doesn't count: otherwise `ex` would cover every program.
    pub fn matches(&self, path: &Path) -> bool {
        let text = |part: Option<&std::ffi::OsStr>| part.map(|part| part.to_string_lossy().into_owned()).unwrap_or_default();
        let (stem, name) = (text(path.file_stem()), text(path.file_name()));
        self.0.is_match(&stem) || self.0.find_iter(&name).any(|found| found.start() < stem.len())
    }

    /// Whether a folder between `root` and the program matches. The names of `root` itself don't count, as they would
    /// cover everything. A program outside it was reached through a link, so all of its folders are tried.
    pub fn matches_subfolder(&self, path: &Path, root: &Path) -> bool {
        let names = |path: &Path| path.iter().map(|part| part.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let (folders, root) = (names(path.parent().unwrap_or(path)), names(root));
        let inside = folders.len() >= root.len() && folders.iter().zip(&root).all(|(a, b)| a.to_lowercase() == b.to_lowercase());
        // Outside, the drive and its separator are skipped.
        folders.iter().skip(if inside { root.len() } else { 2 }).any(|name| self.0.is_match(name))
    }
}

/// A typed or pasted folder path. Only full paths are accepted.
pub fn normalize_folder(input: &str) -> Option<PathBuf> {
    let text = input.trim().trim_matches('"').trim().replace('/', "\\");
    let trimmed = text.trim_end_matches('\\');
    // The root of a drive keeps its separator: `C:` alone means the current folder on that drive.
    let folder = PathBuf::from(if trimmed.ends_with(':') { format!("{trimmed}\\") } else { trimmed.to_owned() });
    folder.is_absolute().then_some(folder)
}

/// Display names compare without regard to case or surrounding spaces.
pub fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// A site entry such as `*inst*`: `*` stands for any characters, dots included.
pub fn is_pattern(site: &str) -> bool {
    site.contains('*')
}

/// Patterns need enough literal text not to match nearly every domain.
pub fn normalize_pattern(input: &str) -> Option<String> {
    const MIN_LITERAL: usize = 3;
    let pattern = input.trim().to_lowercase();
    let valid = pattern.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'*'));
    let literal = pattern.bytes().filter(|byte| *byte != b'*').count();
    (valid && is_pattern(&pattern) && literal >= MIN_LITERAL).then_some(pattern)
}

pub fn pattern_matches(pattern: &str, host: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = host.strip_prefix(first) else { return false };
    let mut middle: Vec<&str> = parts.collect();
    let last = middle.pop().unwrap_or_default();
    for part in middle {
        let Some(found) = rest.find(part) else { return false };
        rest = &rest[found + part.len()..];
    }
    rest.ends_with(last)
}

/// Reduces a typed address or pasted URL to its bare domain. Non-ASCII domains must be given in punycode.
pub fn normalize_site(input: &str) -> Option<String> {
    let lowered = input.trim().to_lowercase();
    let rest = lowered.split_once("://").map_or(lowered.as_str(), |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host).split(':').next()?;
    let host = host.strip_prefix("www.").unwrap_or(host).trim_end_matches('.');
    let label_ok = |label: &str| {
        !label.is_empty() && label.len() <= 63 && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    (host.contains('.') && host.len() <= 253 && host.split('.').all(label_ok)).then(|| host.to_owned())
}

/// Blocking the VPN client itself would stop it from ever reconnecting.
/// Only names are known here, so a client named like none of these goes unrecognized.
pub fn is_vpn_client(path: &Path) -> bool {
    /// Distinctive enough to count anywhere in the name: clients come with services and helpers named after them.
    const FRAGMENTS: [&str; 9] =
        ["vpn", "wireguard", "amneziawg", "hiddify", "mihomo", "v2ray", "nekoray", "nekobox", "shadowsocks"];
    /// Names whose parts also occur in ordinary programs.
    const CLIENTS: [&str; 30] = [
        "throne",
        "thronecore",
        "happ",
        "xray",
        "sing-box",
        "tun2socks",
        "tapctl",
        "clash",
        "clash-verge",
        "clash-verge-service",
        "clash verge",
        "clash for windows",
        "clash-win64",
        "clash-meta",
        "flclash",
        "flclashcore",
        "flclashhelperservice",
        "karing",
        "karingservice",
        "mullvad-daemon",
        "windscribe",
        "windscribeservice",
        "surfshark",
        "surfshark.service",
        "warp-svc",
        "cloudflare warp",
        "tailscaled",
        "tailscale-ipn",
        "psiphon3",
        "psiphon-tunnel-core",
    ];
    path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| {
        let stem = stem.to_lowercase();
        CLIENTS.contains(&stem.as_str()) || FRAGMENTS.iter().any(|fragment| stem.contains(fragment))
    })
}

#[cfg(test)]
mod tests {
    use super::{
        Config, FolderRule, HostFilter, NameFilter, is_valid_filter, is_vpn_client, normalize_folder, normalize_pattern, normalize_site,
        pattern_matches,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn patterns_match_any_subdomain_or_zone() {
        for host in ["instagram.com", "www.instagram.com", "scontent.cdninstagram.com", "instagram.co.uk"] {
            assert!(pattern_matches("*inst*", host), "{host}");
        }
        assert!(!pattern_matches("*inst*", "example.com"));
        assert!(pattern_matches("*.example.*", "a.example.org"));
        assert!(!pattern_matches("*.example.*", "example.org"));
        assert!(pattern_matches("inst*", "instagram.com"));
        assert!(!pattern_matches("inst*", "myinstagram.com"));
        assert!(pattern_matches("*.ru", "example.ru"));
        assert!(!pattern_matches("*.ru", "example.ru.com"));
        assert!(!pattern_matches("abc*abc", "abc"));
    }

    #[test]
    fn patterns_need_real_text() {
        assert_eq!(normalize_pattern(" *INST* ").as_deref(), Some("*inst*"));
        for input in ["*", "**", "*a*", "*in st*", "inst", "https://*inst*/"] {
            assert_eq!(normalize_pattern(input), None, "{input}");
        }
    }

    fn filter(patterns: &[&str]) -> HostFilter {
        let mut filter = HostFilter::default();
        filter.update(&patterns.iter().map(|pattern| (*pattern).to_owned()).collect::<Vec<_>>());
        filter
    }

    #[test]
    fn filters_match_keywords_and_anchored_patterns() {
        let filter = filter(&["ads", r"^cdn\.", r"\.ru$"]);
        assert!(filter.excludes("my-ads-server.example.com"));
        assert!(filter.excludes("ADS.example.com"));
        assert!(filter.excludes("cdn.example.com"));
        assert!(filter.excludes("example.ru"));
        assert!(!filter.excludes("static.cdn.example.com"));
        assert!(!filter.excludes("example.com"));
    }

    #[test]
    fn no_filters_exclude_nothing() {
        assert!(!filter(&[]).excludes("example.com"));
    }

    #[test]
    fn a_broken_pattern_does_not_disable_the_others() {
        let filter = filter(&["(unclosed", "ads"]);
        assert!(filter.excludes("ads.example.com"));
        assert!(!filter.excludes("example.com"));
    }

    #[test]
    fn invalid_or_empty_patterns_are_refused() {
        assert!(is_valid_filter(r"^ads\."));
        assert!(!is_valid_filter("(unclosed"));
        assert!(!is_valid_filter(""));
    }

    fn covers(pattern: &str, name: &str) -> bool {
        NameFilter::new(pattern).unwrap().matches(&Path::new(r"C:\Program Files\WindowsApps\Chess_1.0").join(name))
    }

    #[test]
    fn a_word_matches_anywhere_in_the_program_name() {
        for name in ["ChatGPT.exe", "chrome.exe", "Launcher.exe", "SearchHost.EXE", "ch.exe"] {
            assert!(covers("ch", name), "{name}");
        }
        assert!(!covers("ch", "Calculator.exe"), "the folder's own name must not count");
        assert!(covers("", "Calculator.exe"));
    }

    #[test]
    fn regular_expressions_apply_to_the_name() {
        assert!(covers("^ch", "chrome.exe") && !covers("^ch", "Launcher.exe"));
        assert!(covers("^chrome$", "Chrome.exe") && !covers("^chrome$", "chrome_proxy.exe"));
        assert!(covers(r"^chrome\.exe$", "chrome.exe"));
        assert!(covers("chat|claude", "claude.exe") && covers("чат", "МойЧат.exe"));
        assert!(!covers("ex", "claude.exe") && covers("ex", "codex.exe"), "the extension alone must not count");
        assert!(NameFilter::new("(unclosed").is_none());
    }

    #[test]
    fn subfolder_names_count_only_below_the_rule() {
        let root = Path::new(r"c:\program files\windowsapps");
        let matches = |pattern: &str, path: &str| NameFilter::new(pattern).unwrap().matches_subfolder(Path::new(path), root);
        let helper = r"C:\Program Files\WindowsApps\Claude_1.0_x64\app\helper.exe";
        assert!(matches("claude", helper) && matches("^claude_", helper) && matches("^app$", helper));
        assert!(!matches("windowsapps|program", helper), "the rule's own folder must not count");
        assert!(!matches("helper", helper), "the file name is compared separately");
        assert!(matches("claude", r"D:\WindowsApps\Claude_1.0_x64\helper.exe"), "behind a link to another drive");
    }

    #[test]
    fn folders_are_accepted_as_full_paths() {
        let expected = Some(PathBuf::from(r"C:\Program Files\WindowsApps"));
        for input in [r"C:\Program Files\WindowsApps", r#" "C:\Program Files\WindowsApps\" "#, "C:/Program Files/WindowsApps/"] {
            assert_eq!(normalize_folder(input), expected, "{input}");
        }
        assert_eq!(normalize_folder("D:"), Some(PathBuf::from(r"D:\")));
        assert_eq!(normalize_folder(r"D:\"), Some(PathBuf::from(r"D:\")));
        for input in ["", "WindowsApps", r"\WindowsApps", r"C:apps"] {
            assert_eq!(normalize_folder(input), None, "{input}");
        }
    }

    #[test]
    fn installed_vpn_clients_are_never_blocked() {
        for name in ["AmneziaVPN.exe", "AmneziaVPN-service.exe", "tun2socks.exe", "amneziawg.exe", "openvpn.exe", "AdGuardVpn.Launcher.exe"] {
            assert!(is_vpn_client(&Path::new(r"C:\Program Files\AmneziaVPN").join(name)), "{name}");
        }
        for name in ["Hiddify.exe", "HiddifyCli.exe", "ProtonVPN.Client.exe", "ProtonVPNService.exe", "verge-mihomo.exe", "v2rayN.exe", "FlClash.exe"] {
            assert!(is_vpn_client(Path::new(name)), "{name}");
        }
        for name in ["chrome.exe", "claude.exe", "Clash Royale.exe", "WarpTerminal.exe", "happy.exe"] {
            assert!(!is_vpn_client(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn a_folder_rule_is_enough_to_protect_and_survives_saving() {
        let mut config: Config = serde_json::from_str(r#"{"trusted":[{"id":"home","name":"Home"}]}"#).unwrap();
        assert!(config.folders.is_empty() && !config.can_enable());
        config.folders.push(FolderRule { folder: r"C:\Program Files\WindowsApps".into(), pattern: "ch".into(), match_subfolders: true });
        let old: FolderRule = serde_json::from_str(r#"{"folder":"C:\\Apps","pattern":"ch"}"#).unwrap();
        assert!(!old.match_subfolders, "rules from 1.7.0 keep their meaning");
        assert!(config.can_enable());
        let saved = serde_json::to_string(&config).unwrap();
        assert!(serde_json::from_str::<Config>(&saved).unwrap() == config);
    }

    #[test]
    fn settings_from_older_versions_still_load() {
        let old = r#"{"enabled":true,"sites":["example.com"],"server_check":true,"allowed_servers":["203.0.113.1"]}"#;
        let config: Config = serde_json::from_str(old).unwrap();
        assert!(config.enabled && config.notifications && config.overlay && config.update_check && !config.autostart);
        assert_eq!(config.allowed_servers, ["203.0.113.1".parse::<std::net::IpAddr>().unwrap()]);
        assert_eq!(config.server_name(config.allowed_servers[0]), None);
    }

    #[test]
    fn apps_are_remembered_by_name() {
        let mut config = Config::default();
        let missing = std::path::PathBuf::from(r"C:\nowhere\app-1.0\Discord.exe");
        config.add_app(missing.clone(), "Discord");
        assert_eq!(config.app_name(&missing), Some("Discord"));
        let current = std::env::current_exe().unwrap();
        config.add_app(current.clone(), "discord");
        assert_eq!(config.apps, std::slice::from_ref(&current), "the copy whose file is gone is replaced");
        assert_eq!(config.paths_named("DISCORD"), std::slice::from_ref(&current));
        config.remove_apps(&[current]);
        assert!(config.apps.is_empty() && config.app_names.is_empty());
    }

    #[test]
    fn reduces_urls_to_the_domain() {
        for input in ["example.com", " Example.COM ", "www.example.com", "https://www.example.com:8443/a?b#c", "https://user@example.com/"] {
            assert_eq!(normalize_site(input).as_deref(), Some("example.com"), "{input}");
        }
        assert_eq!(normalize_site("a.b.example.com").as_deref(), Some("a.b.example.com"));
        assert_eq!(normalize_site("xn--e1afmkfd.xn--p1ai").as_deref(), Some("xn--e1afmkfd.xn--p1ai"));
    }

    #[test]
    fn rejects_what_is_not_a_domain() {
        for input in ["", "localhost", "exa mple.com", "пример.рф", "example..com", "https://"] {
            assert_eq!(normalize_site(input), None, "{input}");
        }
    }
}
