//! Keeps the list of programs covered by folder rules current, on its own thread.
//!
//! The filtering layer knows programs only by their full path, so a rule has to be turned into a list of files, and the
//! list renewed when something is installed or updated. It is also saved to disk: at startup a block must cover these
//! programs at once, before the folders have been read again.

use crate::config::{self, FolderRule, NameFilter};
use crate::platform::folder_scan::{self, ChangeWatch, Found};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Changes behind a junction to another drive bring no notification.
const REFRESH_INTERVAL: Duration = Duration::from_secs(300);
/// For folders Windows can't watch, or that don't exist yet.
const UNWATCHED_INTERVAL: Duration = Duration::from_secs(15);
/// An installer changes files for minutes. Resting as long as the last scan took keeps the load at half a core.
const MAX_REST: Duration = Duration::from_secs(5);
const CACHE_FILE: &str = "folders.json";

type Known = BTreeMap<PathBuf, Vec<PathBuf>>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Problem {
    BadPattern,
    Searching,
    Missing,
    Incomplete,
}

pub struct RuleView {
    pub rule: FolderRule,
    pub programs: Vec<PathBuf>,
    pub problem: Option<Problem>,
}

#[derive(Default)]
pub struct FolderView {
    pub rules: Vec<RuleView>,
    /// Every program covered by any rule, once.
    pub programs: Arc<Vec<PathBuf>>,
}

#[derive(Default)]
struct State {
    rules: Vec<FolderRule>,
    /// What each folder holds, before patterns are applied.
    found: BTreeMap<PathBuf, Found>,
    /// Folders whose list comes from a scan of this run rather than from disk.
    scanned: BTreeSet<PathBuf>,
    generation: u64,
    view: Arc<FolderView>,
}

type Cell = (Mutex<State>, Condvar);

pub struct FolderWatch(Arc<Cell>);

impl FolderWatch {
    pub fn spawn(on_change: fn()) -> Self {
        let found = load().into_iter().map(|(folder, programs)| (folder, Found { programs, ..Found::default() })).collect();
        let cell: Arc<Cell> = Arc::new((Mutex::new(State { found, ..State::default() }), Condvar::new()));
        let worker = cell.clone();
        std::thread::spawn(move || run(&worker, on_change));
        Self(cell)
    }

    pub fn observe(&self, rules: &[FolderRule]) -> Arc<FolderView> {
        let mut state = self.0.0.lock().unwrap();
        if state.rules != rules {
            state.rules = rules.to_vec();
            state.generation += 1;
            state.refresh_view();
            self.0.1.notify_all();
        }
        state.view.clone()
    }
}

impl State {
    fn refresh_view(&mut self) {
        self.view = Arc::new(view(&self.rules, &self.found, &self.scanned));
    }

    /// Returns whether the outcome differs from what was known.
    fn store(&mut self, folder: &Path, mut found: Found) -> bool {
        let known = self.found.get(folder);
        if found.incomplete && let Some(known) = known {
            // What can't be read right now is still covered while its file is there.
            let read: BTreeSet<PathBuf> = found.programs.drain(..).collect();
            let kept = known.programs.iter().filter(|program| !read.contains(*program) && program.exists()).cloned();
            found.programs = kept.chain(read.iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect();
        }
        let news = known != Some(&found);
        let first = self.scanned.insert(folder.to_path_buf());
        if news {
            self.found.insert(folder.to_path_buf(), found);
        }
        if news || first {
            self.refresh_view();
        }
        news || first
    }

    fn known(&self) -> Known {
        let wanted = |folder: &PathBuf| self.rules.iter().any(|rule| rule.folder == *folder);
        self.found.iter().filter(|(folder, _)| wanted(folder)).map(|(folder, found)| (folder.clone(), found.programs.clone())).collect()
    }
}

fn view(rules: &[FolderRule], found: &BTreeMap<PathBuf, Found>, scanned: &BTreeSet<PathBuf>) -> FolderView {
    let mut all = BTreeSet::new();
    let rules = rules
        .iter()
        .map(|rule| {
            let folder = found.get(&rule.folder);
            let filter = NameFilter::new(&rule.pattern);
            let programs = match (&filter, folder) {
                (Some(filter), Some(folder)) => matching(&folder.programs, filter, rule.match_subfolders.then_some(&*rule.folder)),
                _ => Vec::new(),
            };
            all.extend(programs.iter().cloned());
            let problem = match folder {
                _ if filter.is_none() => Some(Problem::BadPattern),
                _ if !scanned.contains(&rule.folder) => Some(Problem::Searching),
                Some(folder) if folder.missing => Some(Problem::Missing),
                Some(folder) if folder.incomplete => Some(Problem::Incomplete),
                _ => None,
            };
            RuleView { rule: rule.clone(), programs, problem }
        })
        .collect();
    FolderView { rules, programs: Arc::new(all.into_iter().collect()) }
}

/// The programs a rule covers. A broad pattern must not catch what brings the internet back: the VPN client, Windows
/// itself, and KillSwitch, which checks the VPN's address. With `root`, names of its subfolders count as well.
pub fn matching(programs: &[PathBuf], filter: &NameFilter, root: Option<&Path>) -> Vec<PathBuf> {
    let own = std::env::current_exe().and_then(std::fs::canonicalize).map(folder_scan::plain).ok();
    programs
        .iter()
        .filter(|path| filter.matches(path) || root.is_some_and(|root| filter.matches_subfolder(path, root)))
        .filter(|path| !config::is_vpn_client(path) && !folder_scan::is_windows_path(path) && own.as_ref() != Some(*path))
        .cloned()
        .collect()
}

/// When one folder is to be read again.
struct Schedule {
    watch: Option<ChangeWatch>,
    pending: bool,
    not_before: Instant,
    refresh_at: Instant,
}

impl Schedule {
    fn new(now: Instant) -> Self {
        Self { watch: None, pending: true, not_before: now, refresh_at: now }
    }

    fn is_due(&mut self, folder: &Path, now: Instant) -> bool {
        match self.watch.as_ref().map(ChangeWatch::changed) {
            Some(Ok(changed)) => self.pending |= changed,
            Some(Err(_)) => {
                self.watch = None;
                self.pending = true;
            }
            None => {}
        }
        if self.watch.is_none() {
            // Armed before the folder is read, so nothing added meanwhile is missed.
            self.watch = ChangeWatch::new(folder);
            self.pending |= self.watch.is_some();
        }
        self.pending |= now >= self.refresh_at;
        self.pending && now >= self.not_before
    }

    fn finished(&mut self, took: Duration, now: Instant) {
        self.pending = false;
        self.not_before = now + took.min(MAX_REST);
        self.refresh_at = now + if self.watch.is_some() { REFRESH_INTERVAL } else { UNWATCHED_INTERVAL };
    }
}

fn run((state, changed): &Cell, on_change: fn()) {
    let mut schedules: HashMap<PathBuf, Schedule> = HashMap::new();
    let never = AtomicBool::new(false);
    loop {
        let guard = changed.wait_while(state.lock().unwrap(), |state| state.rules.is_empty() && state.scanned.is_empty()).unwrap();
        let folders: BTreeSet<PathBuf> = guard.rules.iter().map(|rule| rule.folder.clone()).collect();
        let generation = guard.generation;
        drop(guard);

        schedules.retain(|folder, _| folders.contains(folder));
        state.lock().unwrap().scanned.retain(|folder| folders.contains(folder));
        for folder in &folders {
            let started = Instant::now();
            let schedule = schedules.entry(folder.clone()).or_insert_with(|| Schedule::new(started));
            if !schedule.is_due(folder, started) {
                continue;
            }
            let Some(found) = folder_scan::programs(folder, &never) else { continue };
            schedule.finished(started.elapsed(), Instant::now());
            let mut guard = state.lock().unwrap();
            if guard.store(folder, found) {
                save(&guard.known());
                drop(guard);
                on_change();
            }
        }
        let guard = state.lock().unwrap();
        drop(changed.wait_timeout_while(guard, POLL_INTERVAL, |state| state.generation == generation).unwrap());
    }
}

fn load() -> Known {
    std::fs::read(config::data_path(CACHE_FILE)).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default()
}

fn save(known: &Known) {
    if let Ok(data) = serde_json::to_vec(known) {
        let _ = std::fs::write(config::data_path(CACHE_FILE), data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::folder_scan::tests::TempFolder;

    fn rule(folder: &str, pattern: &str) -> FolderRule {
        FolderRule { folder: folder.into(), pattern: pattern.into(), match_subfolders: false }
    }

    fn found(programs: &[&str]) -> Found {
        Found { programs: programs.iter().map(PathBuf::from).collect(), ..Found::default() }
    }

    #[test]
    fn a_rule_covers_only_matching_programs() {
        let apps = r"C:\Program Files\WindowsApps";
        let chat = r"C:\Program Files\WindowsApps\OpenAI.ChatGPT_1.0\app\ChatGPT.exe";
        let calc = r"C:\Program Files\WindowsApps\Calc_1.0\Calculator.exe";
        let folders = BTreeMap::from([(PathBuf::from(apps), found(&[calc, chat]))]);
        let scanned = BTreeSet::from([PathBuf::from(apps)]);
        let view = view(&[rule(apps, "ch"), rule(apps, "")], &folders, &scanned);
        assert_eq!(view.rules[0].programs, [PathBuf::from(chat)]);
        assert_eq!(view.rules[1].programs.len(), 2, "an empty pattern covers the whole folder");
        assert_eq!(view.programs.len(), 2, "a program under two rules is blocked once");
        assert!(view.rules.iter().all(|rule| rule.problem.is_none()));
    }

    #[test]
    fn a_rule_can_cover_helpers_by_the_folder_of_their_app() {
        let apps = r"C:\Program Files\WindowsApps";
        let programs = [r"C:\Program Files\WindowsApps\Claude_1.0\app\node.exe", r"C:\Program Files\WindowsApps\Claude_1.0\openvpn.exe"];
        let folders = BTreeMap::from([(PathBuf::from(apps), found(&programs))]);
        let by_folder = FolderRule { match_subfolders: true, ..rule(apps, "claude") };
        let view = view(&[rule(apps, "claude"), by_folder], &folders, &BTreeSet::new());
        assert!(view.rules[0].programs.is_empty());
        assert_eq!(view.rules[1].programs, [PathBuf::from(programs[0])], "VPN clients stay spared");
    }

    #[test]
    fn a_broad_rule_spares_the_vpn_windows_and_killswitch() {
        let windows = std::env::var("SystemRoot").unwrap();
        let own = folder_scan::plain(std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap());
        let programs = [
            PathBuf::from(r"C:\Program Files\AmneziaVPN\AmneziaVPN.exe"),
            PathBuf::from(r"C:\Program Files\AmneziaVPN\AmneziaVPN-service.exe"),
            PathBuf::from(r"C:\Program Files\AmneziaVPN\tun2socks.exe"),
            PathBuf::from(r"C:\Program Files\OpenVPN\bin\openvpn.exe"),
            PathBuf::from(format!(r"{windows}\System32\svchost.exe")),
            own,
            PathBuf::from(r"C:\Apps\chat.exe"),
        ];
        assert_eq!(matching(&programs, &NameFilter::new("").unwrap(), None), [PathBuf::from(r"C:\Apps\chat.exe")]);
    }

    #[test]
    fn programs_known_from_disk_are_covered_before_the_first_scan() {
        let folders = BTreeMap::from([(PathBuf::from(r"C:\Apps"), found(&[r"C:\Apps\chat.exe"]))]);
        let view = view(&[rule(r"C:\Apps", "ch"), rule(r"C:\New", "ch"), rule(r"C:\Apps", "(")], &folders, &BTreeSet::new());
        assert_eq!(view.programs.len(), 1);
        assert_eq!(view.rules[0].problem, Some(Problem::Searching));
        assert_eq!(view.rules[1].problem, Some(Problem::Searching));
        assert_eq!(view.rules[2].problem, Some(Problem::BadPattern));
    }

    #[test]
    fn an_incomplete_scan_keeps_programs_that_still_exist() {
        let folder = TempFolder::new("incomplete");
        let (kept, seen) = (folder.file("kept.exe", "x"), folder.file("seen.exe", "x"));
        let gone = folder.0.join("gone.exe");
        let mut state = State::default();
        assert!(state.store(&folder.0, Found { programs: vec![gone, kept.clone()], ..Found::default() }));
        assert!(state.store(&folder.0, Found { programs: vec![seen.clone()], incomplete: true, ..Found::default() }));
        assert_eq!(state.found[&folder.0].programs, [kept, seen.clone()]);
        assert!(state.store(&folder.0, Found { programs: vec![seen.clone()], ..Found::default() }));
        assert_eq!(state.found[&folder.0].programs, std::slice::from_ref(&seen), "a complete scan is taken as it is");
        assert!(!state.store(&folder.0, Found { programs: vec![seen], ..Found::default() }), "nothing new");
    }

    #[test]
    fn a_folder_is_read_at_once_then_only_after_changes() {
        let folder = TempFolder::new("schedule");
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        assert!(schedule.is_due(&folder.0, start));
        schedule.finished(Duration::from_secs(60), start);
        assert!(!schedule.is_due(&folder.0, start + MAX_REST));
        assert!(schedule.is_due(&folder.0, start + REFRESH_INTERVAL));
        schedule.finished(Duration::from_secs(60), start);
        folder.file("new.exe", "x");
        std::thread::sleep(Duration::from_millis(500));
        assert!(!schedule.is_due(&folder.0, start), "rests after a long scan");
        assert!(schedule.is_due(&folder.0, start + MAX_REST), "the change is remembered while resting");
    }
}
