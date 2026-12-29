//! The reels on this PC: one JSON file each in `<data>/reels` (docs/plan/REELS.md, D7). Every call
//! here blocks on the disk: run it off the async threads.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use super::doc::{Ms, ReelDoc, Word};
use super::find::WhyKind;
use crate::clips::edit::write_new_then_rename;
use crate::clips::{open_plain, trash_file};
use crate::{EngineError, now};

pub const MAX_REELS: usize = 500;
const MAX_EXPORTS: usize = 2_000;
/// The most a reel's file may be: a bigger one is neither written nor read.
const MAX_FILE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Why {
    pub kind: WhyKind,
    pub label: String,
}

impl From<WhyKind> for Why {
    fn from(kind: WhyKind) -> Self {
        Why { kind, label: kind.label().into() }
    }
}

/// The recording a reel came from, and where in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub clip: String,
    pub at: Ms,
}

/// A reel as the pages list it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReelSummary {
    pub id: String,
    pub rev: u64,
    pub title: String,
    pub dur: Ms,
    /// None: not decided yet.
    pub keep: Option<bool>,
    pub why: Vec<Why>,
    pub score: u8,
    pub source: Option<Source>,
    /// The last export, a clip id.
    pub exported: Option<String>,
    pub updated: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reel {
    #[serde(flatten)]
    pub summary: ReelSummary,
    pub doc: ReelDoc,
}

/// What a new reel starts with.
#[derive(Debug, Clone)]
pub struct NewReel {
    pub doc: ReelDoc,
    pub why: Vec<Why>,
    pub score: u8,
    pub source: Option<Source>,
}

/// The file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Saved {
    rev: u64,
    keep: Option<bool>,
    why: Vec<Why>,
    score: u8,
    source: Option<Source>,
    exported: Option<String>,
    updated: i64,
    doc: ReelDoc,
}

impl Saved {
    fn summary(&self, id: &str) -> ReelSummary {
        ReelSummary {
            id: id.into(),
            rev: self.rev,
            title: self.doc.title.clone(),
            dur: self.doc.layout_main().1,
            keep: self.keep,
            why: self.why.clone(),
            score: self.score,
            source: self.source.clone(),
            exported: self.exported.clone(),
            updated: self.updated,
        }
    }

    fn reel(self, id: &str) -> Reel {
        Reel { summary: self.summary(id), doc: self.doc }
    }
}

fn refuse(status: u16, code: &'static str, message: impl Into<String>, hint: &str) -> EngineError {
    EngineError::Refused { status, code, message: message.into(), hint: hint.into(), retry_after: None }
}

fn gone() -> EngineError {
    EngineError::Missing {
        code: "reel_not_found",
        message: "That reel isn't here any more.",
        hint: "Reload the list; it may have been deleted.",
    }
}

fn invalid(why: String) -> EngineError {
    refuse(422, "reel_invalid", why, "Undo the last change, then save again.")
}

fn disk(e: &std::io::Error) -> EngineError {
    tracing::warn!(error = %e, "a reel couldn't be written");
    refuse(
        507,
        "reel_not_saved",
        "The reel couldn't be saved to this PC's disk.",
        "Check there is free space, then try again.",
    )
}

/// An id is ours, made of nothing that means anything in a path. At least 8 long (ours are 16), so
/// none is a Windows device name (CON, NUL, COM1).
fn plain_id(id: &str) -> Result<&str, EngineError> {
    let ok = (8..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if ok { Ok(id) } else { Err(gone()) }
}

fn new_id() -> Result<String, EngineError> {
    let mut b = [0_u8; 8];
    getrandom::fill(&mut b).map_err(|e| EngineError::Internal(e.to_string()))?;
    Ok(b.iter().map(|b| format!("{b:02x}")).collect())
}

/// A plain file's bytes, never through a link and never an endless one.
fn read(path: &Path) -> Result<Vec<u8>, EngineError> {
    use std::io::Read;
    let f = open_plain(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => gone(),
        _ => refuse(422, "reel_unreadable", format!("That reel couldn't be read: {e}"), "Try again."),
    })?;
    let mut out = Vec::new();
    f.take(MAX_FILE + 1).read_to_end(&mut out).map_err(|e| EngineError::Internal(e.to_string()))?;
    if out.len() as u64 > MAX_FILE {
        return Err(refuse(422, "reel_unreadable", "That reel's file is too big to be one.", "Delete it."));
    }
    Ok(out)
}

fn damaged(why: &dyn std::fmt::Display) -> EngineError {
    tracing::warn!(error = %why, "a reel couldn't be read");
    refuse(
        422,
        "reel_unreadable",
        "That reel can't be opened: its file is damaged, or a newer Ferrocast made it.",
        "Update the app, or delete the reel.",
    )
}

fn parse(bytes: &[u8]) -> Result<Saved, EngineError> {
    serde_json::from_slice(bytes).map_err(|e| damaged(&e))
}

#[derive(Debug)]
pub struct ReelStore {
    dir: PathBuf,
    /// Checking a revision and writing the next one is one step.
    writing: Mutex<()>,
    trash: Mutex<Option<PathBuf>>,
}

impl ReelStore {
    pub fn new(data: &Path) -> Self {
        Self { dir: data.join("reels"), writing: Mutex::default(), trash: Mutex::default() }
    }

    #[cfg(test)]
    pub(crate) fn set_trash_for_test(&self, dir: PathBuf) {
        *self.trash.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.writing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn path(&self, id: &str) -> Result<PathBuf, EngineError> {
        Ok(self.dir.join(format!("{}.json", plain_id(id)?)))
    }

    /// As written, its document not checked: only for reading names out of it.
    fn saved(&self, id: &str) -> Result<Saved, EngineError> {
        parse(&read(&self.path(id)?)?)
    }

    /// A file can be changed outside the app: what is drawn from it is checked again.
    fn load(&self, id: &str) -> Result<Saved, EngineError> {
        let s = self.saved(id)?;
        s.doc.validate().map_err(|why| damaged(&why))?;
        Ok(s)
    }

    fn write(&self, id: &str, s: &Saved) -> Result<(), EngineError> {
        let bytes = serde_json::to_vec(s).map_err(|e| EngineError::Internal(e.to_string()))?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(invalid("This reel has too much in it to be saved.".into()));
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| disk(&e))?;
        write_new_then_rename(&self.path(id)?, &bytes).map_err(|e| disk(&e))
    }

    fn ids(&self) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        rd.flatten()
            .filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(".json")?.to_string()))
            .filter(|id| plain_id(id).is_ok())
            .collect()
    }

    /// Every reel that can be read, the last changed first.
    pub fn list(&self) -> Vec<ReelSummary> {
        let mut out: Vec<ReelSummary> =
            self.ids().iter().filter_map(|id| Some(self.load(id).ok()?.summary(id))).collect();
        out.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub fn open(&self, id: &str) -> Result<Reel, EngineError> {
        Ok(self.load(id)?.reel(id))
    }

    /// Adds them all, or none.
    pub fn create(&self, new: Vec<NewReel>) -> Result<Vec<Reel>, EngineError> {
        for n in &new {
            n.doc.validate().map_err(invalid)?;
        }
        let _one = self.lock();
        if self.ids().len() + new.len() > MAX_REELS {
            return Err(refuse(
                409,
                "too_many_reels",
                format!("There are {MAX_REELS} reels already."),
                "Delete some you don't need, then try again.",
            ));
        }
        let mut made: Vec<Reel> = Vec::new();
        for n in new {
            let id = new_id()?;
            let s = Saved {
                rev: 1,
                keep: None,
                why: n.why,
                score: n.score,
                source: n.source,
                exported: None,
                updated: now().0,
                doc: n.doc,
            };
            if let Err(e) = self.write(&id, &s) {
                for r in &made {
                    let _ = self.path(&r.summary.id).map(std::fs::remove_file);
                }
                return Err(e);
            }
            made.push(s.reel(&id));
        }
        Ok(made)
    }

    /// Saves an edit of revision `rev`; 409 when it changed since.
    pub fn save(&self, id: &str, doc: ReelDoc, rev: u64) -> Result<Reel, EngineError> {
        doc.validate().map_err(invalid)?;
        let _one = self.lock();
        let mut s = self.load(id)?;
        if s.rev != rev {
            return Err(refuse(
                409,
                "reel_changed",
                "This reel was changed in another window.",
                "Open it again to see the newest one.",
            ));
        }
        if s.doc != doc {
            s.exported = None;
        }
        s.doc = doc;
        s.rev += 1;
        s.updated = now().0;
        self.write(id, &s)?;
        Ok(s.reel(id))
    }

    fn change(&self, id: &str, f: impl FnOnce(&mut Saved)) -> Result<ReelSummary, EngineError> {
        let _one = self.lock();
        let mut s = self.load(id)?;
        f(&mut s);
        self.write(id, &s)?;
        Ok(s.summary(id))
    }

    /// Keep, skip, or undecided again. Not an edit: the revision stays.
    pub fn decide(&self, id: &str, keep: Option<bool>) -> Result<ReelSummary, EngineError> {
        self.change(id, |s| s.keep = keep)
    }

    /// The finished video of revision `rev`; an edit made meanwhile has none yet.
    pub fn exported(&self, id: &str, clip: &str, rev: u64) -> Result<ReelSummary, EngineError> {
        self.change(id, |s| {
            if s.rev == rev {
                s.exported = Some(clip.into());
            }
        })
    }

    /// The title of a reel that uses this file of the user's own, if one does.
    fn using(&self, import: &str) -> Option<String> {
        self.ids().iter().filter_map(|id| self.saved(id).ok()).find(|s| s.doc.uses_import(import)).map(|s| s.doc.title)
    }

    /// One of the user's own files to the Trash, unless a reel uses it; its description is deleted.
    /// One step with saving, so a reel can't take it up in between.
    pub fn remove_import(&self, id: &str, file: &Path) -> Result<(), EngineError> {
        let _one = self.lock();
        if let Some(title) = self.using(id) {
            return Err(refuse(
                409,
                "file_in_use",
                format!("\u{201c}{title}\u{201d} uses this file."),
                "Take it out of that reel first.",
            ));
        }
        let trash = self.trash.lock().unwrap_or_else(PoisonError::into_inner).clone();
        trash_file(file, trash.as_deref())?;
        if let Err(e) = std::fs::remove_file(file.with_extension("json")) {
            tracing::warn!(error = %e, "a removed file's description stayed");
        }
        Ok(())
    }

    /// The clips that exports made. Kept apart from the reels: a finished video stays one when its
    /// reel is deleted.
    fn exports_file(&self) -> PathBuf {
        // Not `.json`: every `.json` here is a reel.
        self.dir.join("exported.clips")
    }

    fn export_list(&self) -> Vec<String> {
        let list = match read(&self.exports_file()) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| e.to_string()),
            Err(EngineError::Missing { .. }) => return Vec::new(),
            Err(e) => Err(e.to_string()),
        };
        list.unwrap_or_else(|why| {
            tracing::warn!(error = %why, "the list of finished reels can't be read");
            Vec::new()
        })
    }

    pub fn exports(&self) -> HashSet<String> {
        self.export_list().into_iter().collect()
    }

    /// Notes a clip an export made. `folder`: the clips folder, to drop the ones no longer in it.
    pub fn note_export(&self, clip: &str, folder: &Path) -> Result<(), EngineError> {
        let _one = self.lock();
        let mut list = self.export_list();
        list.retain(|c| c != clip && std::fs::symlink_metadata(folder.join(c)).is_ok());
        list.push(clip.into());
        list.drain(..list.len().saturating_sub(MAX_EXPORTS));
        let bytes = serde_json::to_vec(&list).map_err(|e| EngineError::Internal(e.to_string()))?;
        std::fs::create_dir_all(&self.dir).map_err(|e| disk(&e))?;
        write_new_then_rename(&self.exports_file(), &bytes).map_err(|e| disk(&e))
    }

    /// To the Trash; its words go with it (they can be made again).
    pub fn remove(&self, id: &str) -> Result<(), EngineError> {
        let path = self.path(id)?;
        let _one = self.lock();
        if std::fs::symlink_metadata(&path).is_err() {
            return Err(gone());
        }
        let trash = self.trash.lock().unwrap_or_else(PoisonError::into_inner).clone();
        trash_file(&path, trash.as_deref())?;
        let _ = std::fs::remove_file(self.words_path(id)?);
        Ok(())
    }

    fn words_path(&self, id: &str) -> Result<PathBuf, EngineError> {
        Ok(self.dir.join(format!("{}.words", plain_id(id)?)))
    }

    pub fn set_words(&self, id: &str, words: &[Word]) -> Result<(), EngineError> {
        let _one = self.lock();
        self.load(id)?;
        let bytes = serde_json::to_vec(words).map_err(|e| EngineError::Internal(e.to_string()))?;
        write_new_then_rename(&self.words_path(id)?, &bytes).map_err(|e| disk(&e))
    }

    /// What was heard in it, or nothing yet.
    pub fn words(&self, id: &str) -> Result<Vec<Word>, EngineError> {
        self.load(id)?;
        match read(&self.words_path(id)?) {
            Ok(b) => Ok(serde_json::from_slice(&b).unwrap_or_default()),
            Err(EngineError::Missing { .. }) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> ReelDoc {
        serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/full.json")).unwrap()
    }

    fn new() -> NewReel {
        let source = Some(Source { clip: "Stream.mkv".into(), at: 61_000 });
        NewReel { doc: doc(), why: vec![WhyKind::Loud.into()], score: 70, source }
    }

    fn code(e: EngineError) -> &'static str {
        match e {
            EngineError::Refused { code, .. } | EngineError::Missing { code, .. } => code,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn made_saved_decided_and_thrown_away() {
        let t = tempfile::tempdir().unwrap();
        let s = ReelStore::new(t.path());
        assert!(s.list().is_empty());
        let made = s.create(vec![new(), new()]).unwrap();
        let id = made[0].summary.id.clone();
        assert_eq!((s.list().len(), made[0].summary.rev, made[0].summary.dur), (2, 1, 7600));

        let mut d = doc();
        d.title = "Second".into();
        let r = s.save(&id, d.clone(), 1).unwrap();
        assert_eq!((r.summary.rev, r.summary.title.as_str()), (2, "Second"));
        assert_eq!(code(s.save(&id, doc(), 1).unwrap_err()), "reel_changed");
        assert_eq!(s.open(&id).unwrap().doc, d);

        assert_eq!(s.decide(&id, Some(true)).unwrap().keep, Some(true));
        assert_eq!(s.exported(&id, "a.mp4", 1).unwrap().exported, None, "it was edited meanwhile");
        assert_eq!(s.exported(&id, "a.mp4", 2).unwrap().rev, 2);
        assert_eq!(s.save(&id, d, 2).unwrap().summary.exported.as_deref(), Some("a.mp4"));
        assert_eq!(s.save(&id, doc(), 3).unwrap().summary.exported, None, "the file is of an older version");

        assert!(s.words(&id).unwrap().is_empty());
        let w = vec![Word { at: 0, end: 300, text: "क्या".into(), key: false, line: None }];
        s.set_words(&id, &w).unwrap();
        assert_eq!(s.words(&id).unwrap(), w);
        assert_eq!(s.list().len(), 2, "the words are not a reel");

        let bin = t.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        s.set_trash_for_test(bin.clone());
        s.remove(&id).unwrap();
        assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 1);
        assert_eq!(code(s.open(&id).unwrap_err()), "reel_not_found");
        assert_eq!(code(s.remove(&id).unwrap_err()), "reel_not_found");
        assert_eq!(s.list().len(), 1);
    }

    #[test]
    fn a_bad_document_changes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let s = ReelStore::new(t.path());
        let mut bad = new();
        bad.doc.main.clear();
        assert_eq!(code(s.create(vec![new(), bad.clone()]).unwrap_err()), "reel_invalid");
        assert!(s.list().is_empty());
        let id = s.create(vec![new()]).unwrap()[0].summary.id.clone();
        assert_eq!(code(s.save(&id, bad.doc, 1).unwrap_err()), "reel_invalid");
        assert_eq!(s.open(&id).unwrap().doc, doc());
    }

    #[test]
    fn an_id_is_never_a_path_and_a_broken_file_hides_nothing_else() {
        let t = tempfile::tempdir().unwrap();
        let s = ReelStore::new(t.path());
        let made = s.create(vec![new()]).unwrap();
        for bad in ["", "..", "../x", "a/b", "A", "a.b", &"a".repeat(33)] {
            assert_eq!(code(s.open(bad).unwrap_err()), "reel_not_found", "{bad}");
        }
        std::fs::write(t.path().join("reels/brokenfile.json"), b"{").unwrap();
        assert_eq!(s.list().len(), made.len());
        assert_eq!(code(s.open("brokenfile").unwrap_err()), "reel_unreadable");
        #[cfg(unix)]
        {
            let id = &made[0].summary.id;
            std::os::unix::fs::symlink(
                t.path().join(format!("reels/{id}.json")),
                t.path().join("reels/linkedfile.json"),
            )
            .unwrap();
            assert!(s.open("linkedfile").is_err());
            assert_eq!(s.list().len(), 1);
        }
    }

    #[test]
    fn two_saves_of_one_revision_never_both_win() {
        let t = tempfile::tempdir().unwrap();
        let s = std::sync::Arc::new(ReelStore::new(t.path()));
        let id = s.create(vec![new()]).unwrap()[0].summary.id.clone();
        let won: usize = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..8).map(|_| scope.spawn(|| usize::from(s.save(&id, doc(), 1).is_ok()))).collect();
            runs.into_iter().map(|r| r.join().unwrap()).sum()
        });
        assert_eq!((won, s.open(&id).unwrap().summary.rev), (1, 2));
    }

    #[test]
    fn the_list_of_finished_reels_has_an_end_and_forgets_what_is_gone() {
        let t = tempfile::tempdir().unwrap();
        let s = ReelStore::new(t.path());
        let folder = t.path().join("clips");
        std::fs::create_dir(&folder).unwrap();
        let many: Vec<String> = (0..=MAX_EXPORTS).map(|i| format!("{i}.mp4")).collect();
        for name in &many {
            std::fs::write(folder.join(name), b"x").unwrap();
        }
        std::fs::create_dir_all(t.path().join("reels")).unwrap();
        std::fs::write(s.exports_file(), serde_json::to_vec(&many[..MAX_EXPORTS]).unwrap()).unwrap();
        s.note_export(&many[MAX_EXPORTS], &folder).unwrap();
        let kept = s.exports();
        assert_eq!(kept.len(), MAX_EXPORTS);
        assert!(!kept.contains("0.mp4") && kept.contains(&many[MAX_EXPORTS]), "the oldest goes");
        std::fs::remove_file(folder.join("5.mp4")).unwrap();
        s.note_export("1.mp4", &folder).unwrap();
        assert!(!s.exports().contains("5.mp4"));
        assert!(s.list().is_empty(), "the list is not a reel");
        std::fs::write(s.exports_file(), b"{").unwrap();
        assert!(s.exports().is_empty());
    }

    #[test]
    fn a_short_id_is_not_one_of_ours() {
        let t = tempfile::tempdir().unwrap();
        let s = ReelStore::new(t.path());
        std::fs::create_dir_all(t.path().join("reels")).unwrap();
        for id in ["con", "nul", "com1", "abcdefg"] {
            std::fs::write(t.path().join(format!("reels/{id}.json")), b"{").unwrap();
            assert_eq!(code(s.open(id).unwrap_err()), "reel_not_found", "{id}");
        }
    }

    #[test]
    fn a_file_changed_by_hand_into_a_reel_that_cannot_be_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let s = ReelStore::new(t.path());
        let id = s.create(vec![new()]).unwrap()[0].summary.id.clone();
        let at = t.path().join(format!("reels/{id}.json"));
        let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&at).unwrap()).unwrap();
        saved["doc"]["main"][0]["media"] = "gone".into();
        std::fs::write(&at, saved.to_string()).unwrap();
        assert_eq!(code(s.open(&id).unwrap_err()), "reel_unreadable");
    }

    #[test]
    fn a_reel_too_big_to_read_back_is_not_written() {
        let t = tempfile::tempdir().unwrap();
        let s = ReelStore::new(t.path());
        let id = s.create(vec![new()]).unwrap()[0].summary.id.clone();
        let mut big = doc();
        let mut part = big.main[0].clone();
        (part.start, part.end, part.transition, part.cam) = (0, 900, None, None);
        part.layout.panes.retain(|p| p.from == crate::reels::doc::PaneFrom::Main);
        let zoom = crate::reels::doc::Zoom { in_dur: 0, out_dur: 0, at: 0, dur: 1, ..part.zooms[0] };
        part.zooms = (0..100).map(|at| crate::reels::doc::Zoom { at, ..zoom }).collect();
        part.speed = 1.0;
        big.main = (0..200).map(|i| crate::reels::doc::Segment { id: format!("p{i}"), ..part.clone() }).collect();
        let key = crate::reels::doc::Key {
            at: 0,
            ease: crate::reels::doc::Ease::Linear,
            x: 1_234.567_891_234,
            y: 1_234.567_891_234,
            scale: 1.234_567_891,
            rotation: 123.456_789_123,
        };
        let mut over = big.overlays[0].clone();
        (over.at, over.dur, over.fade_in, over.fade_out) = (0, 1_000, 0, 0);
        over.keys = (0..100).map(|at| crate::reels::doc::Key { at, ..key }).collect();
        big.overlays = (0..250).map(|i| crate::reels::doc::Overlay { id: format!("o{i}"), ..over.clone() }).collect();
        (big.texts, big.audio, big.captions) = (Vec::new(), Vec::new(), None);
        big.validate().unwrap();
        assert_eq!(code(s.save(&id, big, 1).unwrap_err()), "reel_invalid");
        assert_eq!(s.open(&id).unwrap().doc, doc(), "the one before is still there");
    }

    #[test]
    fn taking_a_file_away_waits_for_a_save_under_way() {
        let t = tempfile::tempdir().unwrap();
        let s = std::sync::Arc::new(ReelStore::new(t.path()));
        s.set_trash_for_test(t.path().join("bin"));
        std::fs::create_dir(t.path().join("bin")).unwrap();
        let file = t.path().join("a.png");
        std::fs::write(&file, b"x").unwrap();
        let saving = s.lock();
        let other = {
            let (s, file) = (s.clone(), file.clone());
            std::thread::spawn(move || s.remove_import("a.png", &file))
        };
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(!other.is_finished() && file.exists());
        drop(saving);
        other.join().unwrap().unwrap();
        assert!(!file.exists());
    }
}
