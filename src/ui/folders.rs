//! Folder rules: the list on the main screen and the page that edits one rule.

use super::widgets::{self, Row, Trailing, section};
use super::{App, Page, View};
use crate::config::{self, Config, FolderRule, NameFilter};
use crate::platform::folder_scan::{self, Found};
use crate::protection::folder_watch::{self, Problem};
use eframe::egui::{self, Color32, Key, Ui};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Typing `C:\Program Files` passes through `C:\`, which isn't worth searching.
const TYPING_PAUSE: Duration = Duration::from_millis(600);
const MAX_SHOWN: usize = 50;

/// A running or finished search of the folder being edited.
struct Search {
    folder: PathBuf,
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Found>>>,
    found: Option<Found>,
}

impl Search {
    fn start(folder: PathBuf) -> Self {
        let (cancel, result) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None)));
        let (stop, output, target) = (cancel.clone(), result.clone(), folder.clone());
        std::thread::spawn(move || {
            let found = folder_scan::programs(&target, &stop);
            *output.lock().unwrap() = found;
        });
        Self { folder, cancel, result, found: None }
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// The rule being added or edited.
pub(super) struct Draft {
    original: Option<FolderRule>,
    folder: String,
    pattern: String,
    match_subfolders: bool,
    typed_at: Option<Instant>,
    search: Option<Search>,
    /// Programs matching the pattern and switch they are stored with, so they are picked out once and not on every frame.
    preview: Option<(String, bool, Vec<PathBuf>)>,
}

impl Draft {
    fn new(original: Option<FolderRule>) -> Self {
        let (folder, pattern) = original.as_ref().map_or_else(Default::default, |rule| (rule.folder.display().to_string(), rule.pattern.clone()));
        // New rules cover an app together with its helpers.
        let match_subfolders = original.as_ref().is_none_or(|rule| rule.match_subfolders);
        Self { original, folder, pattern, match_subfolders, typed_at: None, search: None, preview: None }
    }

    /// Keeps the search in step with the folder field.
    fn update_search(&mut self) {
        let folder = config::normalize_folder(&self.folder).filter(|folder| !folder_scan::is_windows_path(folder));
        if self.search.as_ref().map(|search| &search.folder) != folder.as_ref() {
            self.search = None;
            self.preview = None;
            if self.typed_at.is_none_or(|typed| typed.elapsed() >= TYPING_PAUSE) {
                self.search = folder.map(Search::start);
            }
        }
        if let Some(search) = &mut self.search
            && search.found.is_none()
        {
            search.found = search.result.lock().unwrap().take();
        }
    }

    fn update_preview(&mut self) {
        let Some(search) = &self.search else { return };
        let Some(found) = &search.found else { return };
        let current = self.preview.as_ref().is_some_and(|(pattern, by_folder, _)| *pattern == self.pattern && *by_folder == self.match_subfolders);
        if !current {
            let root = self.match_subfolders.then_some(&*search.folder);
            // Trimmed as it will be when saved.
            let programs = NameFilter::new(self.pattern.trim()).map(|filter| folder_watch::matching(&found.programs, &filter, root));
            self.preview = Some((self.pattern.clone(), self.match_subfolders, programs.unwrap_or_default()));
        }
    }
}

impl App {
    pub(super) fn folders_section(&mut self, ui: &mut Ui, view: View<'_>, config: &mut Config) {
        let (palette, text) = (&view.palette, view.text);
        let (mut remove, mut edit, mut add) = (None, None, false);
        section(ui, palette, Some(text.folders), Some(text.folders_footer), |group| {
            for (index, rule) in config.folders.iter().enumerate() {
                let title = rule.folder.display().to_string();
                let id = format!("folder {title} {} {}", rule.pattern, rule.match_subfolders);
                let (summary, color) = summary(view, rule);
                let output = group.row(Row::new(&id, &title, Trailing::Remove).subtitle(&summary, color).tappable());
                if output.trailing_clicked {
                    remove = Some(index);
                } else if output.clicked {
                    edit = Some(rule.clone());
                }
            }
            add = group.row(Row::new("add-folder", text.add_folder, Trailing::None).action(palette.accent)).clicked;
        });
        if let Some(index) = remove {
            config.folders.remove(index);
        }
        if add || edit.is_some() {
            self.folder_draft = Some(Draft::new(edit));
            self.notice = None;
            self.page = Page::FolderRule;
        }
    }

    pub(super) fn folder_rule_page(&mut self, ui: &mut Ui, view: View<'_>, config: &mut Config) {
        let (palette, text) = (&view.palette, view.text);
        let Some(draft) = &mut self.folder_draft else {
            self.page = Page::Home;
            return;
        };
        let nav = widgets::nav_bar(ui, palette, text.folder_rule, text.back, Some(text.done));
        ui.add_space(8.0);
        let folder_field = widgets::text_field(ui, palette, &mut draft.folder, r"C:\Program Files\WindowsApps");
        if folder_field.changed() {
            draft.typed_at = Some(Instant::now());
            self.notice = None;
        }
        let mut browse = false;
        section(ui, palette, None, None, |group| {
            browse = group.row(Row::new("browse-folder", text.choose_folder, Trailing::None).action(palette.accent)).clicked;
        });
        if browse && let Some(folder) = rfd::FileDialog::new().pick_folder() {
            draft.folder = folder.display().to_string();
            draft.typed_at = None;
            self.notice = None;
        }
        ui.add_space(20.0);
        let pattern_field = widgets::text_field(ui, palette, &mut draft.pattern, "ch|^claude");
        if pattern_field.changed() {
            self.notice = None;
        }
        widgets::footnote(ui, text.folder_pattern_footer, palette.secondary);
        section(ui, palette, None, Some(text.folder_subfolders_footer), |group| {
            let switch = Trailing::Switch { on: draft.match_subfolders, enabled: true };
            if group.row(Row::new("match-subfolders", text.folder_subfolders, switch)).trailing_clicked {
                draft.match_subfolders = !draft.match_subfolders;
            }
        });

        draft.update_search();
        draft.update_preview();

        let submitted = pattern_field.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
        let mut leave = nav.back;
        if nav.done || submitted {
            match finished_rule(draft) {
                Ok(rule) => {
                    save_rule(&mut config.folders, draft.original.as_ref(), rule);
                    leave = true;
                }
                Err(Refusal::Folder) => self.notice = Some(text.folder_invalid.to_owned()),
                Err(Refusal::Windows) => self.notice = Some(text.folder_system.to_owned()),
                Err(Refusal::Pattern) => self.notice = Some(text.site_filter_invalid.to_owned()),
            }
        }
        if let Some(notice) = &self.notice {
            widgets::footnote(ui, notice, palette.orange);
        }
        egui::ScrollArea::vertical().id_salt("folder-rule").auto_shrink(false).show(ui, |ui| {
            preview(ui, view, draft);
            ui.add_space(20.0);
        });
        if leave {
            self.folder_draft = None;
            self.notice = None;
            self.page = Page::Home;
        }
    }
}

enum Refusal {
    Folder,
    Windows,
    Pattern,
}

fn finished_rule(draft: &Draft) -> Result<FolderRule, Refusal> {
    let folder = config::normalize_folder(&draft.folder).ok_or(Refusal::Folder)?;
    if folder_scan::is_windows_path(&folder) {
        return Err(Refusal::Windows);
    }
    // An unchanged folder may be gone for now, such as one on a drive that isn't connected.
    if draft.original.as_ref().is_none_or(|rule| rule.folder != folder) && !folder.is_dir() {
        return Err(Refusal::Folder);
    }
    let pattern = draft.pattern.trim().to_owned();
    NameFilter::new(&pattern).ok_or(Refusal::Pattern)?;
    Ok(FolderRule { folder, pattern, match_subfolders: draft.match_subfolders })
}

/// Replaces the edited rule in place, or adds a new one. The same rule is never listed twice.
fn save_rule(rules: &mut Vec<FolderRule>, original: Option<&FolderRule>, rule: FolderRule) {
    let position = original.and_then(|original| rules.iter().position(|existing| existing == original));
    if let Some(position) = position {
        rules.remove(position);
    }
    if !rules.contains(&rule) {
        rules.insert(position.unwrap_or(rules.len()), rule);
    }
}

fn summary(view: View<'_>, rule: &FolderRule) -> (String, Color32) {
    let (palette, text) = (&view.palette, view.text);
    // The monitor may not have seen a rule added a moment ago.
    let Some(known) = view.status.folders.rules.iter().find(|known| known.rule == *rule) else {
        return (text.folder_searching.to_owned(), palette.secondary);
    };
    let skipped = known.programs.iter().filter(|program| view.status.skipped.contains(program)).count();
    match known.problem {
        Some(Problem::BadPattern) => (text.site_filter_invalid.to_owned(), palette.orange),
        Some(Problem::Missing) => (text.folder_missing.to_owned(), palette.orange),
        Some(Problem::Searching) => (text.folder_searching.to_owned(), palette.secondary),
        Some(Problem::Incomplete) => ((text.folder_incomplete)(known.programs.len()), palette.orange),
        None if skipped > 0 => ((text.folder_skipped)(skipped), palette.orange),
        None => {
            let color = if known.programs.is_empty() { palette.orange } else { palette.secondary };
            ((text.folder_programs)(&rule.pattern, known.programs.len()), color)
        }
    }
}

fn preview(ui: &mut Ui, view: View<'_>, draft: &Draft) {
    let (palette, text) = (&view.palette, view.text);
    let Some(search) = &draft.search else { return };
    let Some(found) = &search.found else {
        widgets::footnote(ui, text.folder_searching, palette.secondary);
        return;
    };
    let programs = draft.preview.as_ref().map_or(&[][..], |(_, _, programs)| programs);
    if found.missing {
        widgets::footnote(ui, text.folder_missing, palette.orange);
        return;
    }
    if found.incomplete {
        widgets::footnote(ui, &(text.folder_incomplete)(programs.len()), palette.orange);
    }
    if programs.is_empty() {
        widgets::footnote(ui, text.folder_nothing, palette.orange);
        return;
    }
    widgets::footnote(ui, text.folder_vpn_warning, palette.secondary);
    let more = programs.len().saturating_sub(MAX_SHOWN);
    let footer = (more > 0).then(|| (text.folder_more)(more));
    section(ui, palette, Some(&(text.folder_matches)(programs.len())), footer.as_deref(), |group| {
        for program in programs.iter().take(MAX_SHOWN) {
            let (name, place) = describe(program, &search.folder);
            group.row(Row::new(&place, &name, Trailing::None).subtitle(&place, palette.secondary));
        }
    });
}

/// The file name, and where the file is, starting from the rule's folder when it is inside it.
fn describe(program: &Path, folder: &Path) -> (String, String) {
    let name = program.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let place = program.strip_prefix(folder).unwrap_or(program);
    (name, place.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(folder: &str, pattern: &str) -> FolderRule {
        FolderRule { folder: folder.into(), pattern: pattern.into(), match_subfolders: false }
    }

    #[test]
    fn an_edited_rule_keeps_its_place_and_is_never_doubled() {
        let mut rules = vec![rule(r"C:\A", "a"), rule(r"C:\B", "b")];
        let original = rules[0].clone();
        save_rule(&mut rules, Some(&original), rule(r"C:\A", "ch"));
        assert_eq!(rules, [rule(r"C:\A", "ch"), rule(r"C:\B", "b")]);
        save_rule(&mut rules, None, rule(r"C:\B", "b"));
        assert_eq!(rules.len(), 2);
        save_rule(&mut rules, None, rule(r"C:\B", "c"));
        assert_eq!(rules[2], rule(r"C:\B", "c"), "one folder may have several rules");
        save_rule(&mut rules, Some(&rule(r"C:\B", "c")), rule(r"C:\B", "b"));
        assert_eq!(rules.len(), 2, "editing one rule into another leaves one");
    }

    #[test]
    fn a_draft_is_checked_before_saving() {
        let draft = |folder: &str, pattern: &str| Draft { folder: folder.into(), pattern: pattern.into(), ..Draft::new(None) };
        let folder = std::env::temp_dir().display().to_string();
        assert!(finished_rule(&draft(&folder, " ch ")).is_ok_and(|rule| rule.pattern == "ch"));
        assert!(matches!(finished_rule(&draft(&folder, "(")), Err(Refusal::Pattern)));
        assert!(matches!(finished_rule(&draft("WindowsApps", "ch")), Err(Refusal::Folder)));
        assert!(matches!(finished_rule(&draft(r"C:\no such folder\at all", "ch")), Err(Refusal::Folder)));
        assert!(matches!(finished_rule(&draft(&std::env::var("SystemRoot").unwrap(), "ch")), Err(Refusal::Windows)));
    }
}
