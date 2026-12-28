#![cfg(unix)]
#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::{File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use kino_donor::catalog::index::SharedIndex;
use kino_donor::catalog::scan::{FilmNumbers, RETRY_PASS, ScanCtx, Scanner, TRIGGER_DISTANCE};
use kino_donor::catalog::state::{PUBLISH_FILE, StateDir};
use kino_donor::config::Config;
use kino_donor::fsroot::Roots;
use kino_donor::shutdown::Stop;
use kino_donor::types::{Kind, ProbeMeta, ProbeOutcome};

const TREES: u64 = 400;
const WORKERS: usize = 8;
const FILM_SIZE: u64 = 1_048_577;

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((value ^ (value >> 31)) % limit as u64) as usize
    }

    fn pick<T: Clone>(&mut self, values: &[T]) -> Option<T> {
        (!values.is_empty()).then(|| values[self.below(values.len())].clone())
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Rule {
    Empty,
    Everything,
    Unusable,
    Name(String),
}

#[derive(Clone, Debug, Default)]
struct Folder {
    locked: bool,
    rule: Option<Rule>,
}

#[derive(Clone, Debug, Default)]
struct Library {
    folders: BTreeMap<String, Folder>,
    films: BTreeSet<String>,
}

fn above(path: &str) -> Vec<String> {
    let mut found: Vec<String> = Path::new(path)
        .ancestors()
        .skip(1)
        .map(|dir| dir.to_str().unwrap().to_owned())
        .collect();
    found.reverse();
    found
}

impl Library {
    fn readable(&self, path: &str) -> bool {
        above(path)
            .iter()
            .all(|dir| self.folders.get(dir).is_some_and(|folder| !folder.locked))
    }

    fn open_folders(&self) -> Vec<String> {
        self.folders
            .iter()
            .filter(|(path, folder)| !folder.locked && (path.is_empty() || self.readable(path)))
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn has(&self, film: &str) -> bool {
        self.films.contains(film) && self.readable(film)
    }

    fn is_lost(&self) -> bool {
        !self.films.iter().any(|film| self.readable(film))
    }

    fn hides(&self, film: &str) -> bool {
        for dir in above(film) {
            let Some(folder) = self.folders.get(&dir).filter(|folder| !folder.locked) else {
                return false;
            };
            let hidden = match &folder.rule {
                None => false,
                Some(Rule::Empty) => !dir.is_empty(),
                Some(Rule::Everything | Rule::Unusable) => true,
                Some(Rule::Name(name)) => film
                    .split_at(dir.len())
                    .1
                    .split('/')
                    .any(|part| part == name),
            };
            if hidden {
                return true;
            }
        }
        false
    }

    fn shows(&self, film: &str) -> bool {
        self.has(film) && !self.hides(film)
    }
}

struct World {
    random: Random,
    base: PathBuf,
    now: [Library; 2],
    walked: [Option<Library>; 2],
    stages: Vec<[Library; 2]>,
    changes_at: Vec<usize>,
    calls: usize,
    clock: u64,
    next_film: usize,
    log: Vec<String>,
}

impl World {
    fn new(seed: u64, base: &Path) -> Self {
        let mut world = Self {
            random: Random(seed),
            base: base.to_owned(),
            now: [Library::default(), Library::default()],
            walked: [None, None],
            stages: Vec::new(),
            changes_at: Vec::new(),
            calls: 0,
            clock: 0,
            next_film: 0,
            log: Vec::new(),
        };
        for library in 0..2 {
            world.make_folder(library, "");
            for _ in 0..=world.random.below(5) {
                let folder = world.new_folder(library, "");
                world.add_film(library, &folder);
            }
            if world.random.below(3) == 0 {
                world.add_rule(library);
            }
        }
        world
    }

    fn path(&self, library: usize, rel: &str) -> PathBuf {
        self.base.join(["movies", "tv"][library]).join(rel)
    }

    fn stamp(&mut self, path: &Path) {
        self.clock += 1;
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + self.clock);
        File::open(path).unwrap().set_modified(time).unwrap();
    }

    fn touch_folder_of(&mut self, library: usize, rel: &str) {
        let folder = self.path(library, above(rel).last().unwrap());
        self.stamp(&folder);
    }

    fn make_folder(&mut self, library: usize, rel: &str) {
        std::fs::create_dir(self.path(library, rel)).unwrap();
        self.now[library]
            .folders
            .insert(rel.to_owned(), Folder::default());
        let path = self.path(library, rel);
        self.stamp(&path);
        if !rel.is_empty() {
            self.touch_folder_of(library, rel);
        }
    }

    fn new_folder(&mut self, library: usize, start: &str) -> String {
        let mut folder = start.to_owned();
        while above(&format!("{folder}/x")).len() < 5 && self.random.below(3) != 0 {
            let name = ["a", "b"][self.random.below(2)];
            let next = if folder.is_empty() {
                name.to_owned()
            } else {
                format!("{folder}/{name}")
            };
            match self.now[library].folders.get(&next) {
                Some(existing) if existing.locked => break,
                Some(_) => {}
                None => self.make_folder(library, &next),
            }
            folder = next;
        }
        folder
    }

    fn film_path(&mut self, library: usize, folder: &str) -> String {
        self.next_film += 1;
        let name = format!("{}{}.mkv", ["m", "t"][library], self.next_film);
        if folder.is_empty() {
            name
        } else {
            format!("{folder}/{name}")
        }
    }

    fn add_film(&mut self, library: usize, folder: &str) {
        let film = self.film_path(library, folder);
        File::create(self.path(library, &film))
            .unwrap()
            .set_len(FILM_SIZE)
            .unwrap();
        self.touch_folder_of(library, &film);
        self.now[library].films.insert(film);
    }

    fn add_rule(&mut self, library: usize) {
        let Some(folder) = self.random.pick(&self.now[library].open_folders()) else {
            return;
        };
        let films: Vec<String> = self.now[library].films.iter().cloned().collect();
        let rule = match self.random.below(6) {
            0 => Rule::Empty,
            1 => Rule::Everything,
            2 => Rule::Unusable,
            3 => Rule::Name(["a", "b"][self.random.below(2)].to_owned()),
            _ => match self.random.pick(&films) {
                Some(film) => Rule::Name(film.rsplit('/').next().unwrap().to_owned()),
                None => Rule::Empty,
            },
        };
        self.set_rule(library, &folder, rule);
    }

    fn set_rule(&mut self, library: usize, folder: &str, rule: Rule) {
        self.remove_rule(library, folder);
        let path = self.path(library, folder).join(".kinoignore");
        let text = match &rule {
            Rule::Empty => String::new(),
            Rule::Everything | Rule::Unusable => "*\n".to_owned(),
            Rule::Name(name) => format!("{name}\n"),
        };
        std::fs::write(&path, text).unwrap();
        self.stamp(&path);
        if rule == Rule::Unusable {
            set_mode(&path, 0o000);
        }
        let folder_path = self.path(library, folder);
        self.stamp(&folder_path);
        self.log.push(format!("{library}: {rule:?} in /{folder}"));
        self.now[library].folders.get_mut(folder).unwrap().rule = Some(rule);
    }

    fn remove_rule(&mut self, library: usize, folder: &str) {
        let known = self.now[library].folders.get_mut(folder).unwrap();
        if known.rule.take().is_some() {
            let path = self.path(library, folder);
            std::fs::remove_file(path.join(".kinoignore")).unwrap();
            self.stamp(&path);
            self.log.push(format!("{library}: no rule in /{folder}"));
        }
    }

    fn lock(&mut self, library: usize, folder: &str, locked: bool) {
        let mode = if locked { 0o000 } else { 0o700 };
        set_mode(&self.path(library, folder), mode);
        self.now[library].folders.get_mut(folder).unwrap().locked = locked;
        self.log
            .push(format!("{library}: locked={locked} /{folder}"));
    }

    fn unlock_all(&mut self, library: usize) {
        let folders: Vec<String> = self.now[library].folders.keys().cloned().collect();
        for folder in folders {
            if self.now[library].folders[&folder].locked {
                self.lock(library, &folder, false);
            }
        }
    }

    fn unmount(&mut self, library: usize) {
        if self.now[library].folders.is_empty() {
            return;
        }
        self.unlock_all(library);
        let films: Vec<String> = self.now[library].films.iter().cloned().collect();
        if self.random.below(2) == 0
            && let Some(film) = self.random.pick(&films)
        {
            let name = film.rsplit('/').next().unwrap().to_owned();
            self.set_rule(library, "", Rule::Name(name));
        }
        let root = self.path(library, "");
        for entry in std::fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else if path.file_name().unwrap() != ".kinoignore" {
                std::fs::remove_file(path).unwrap();
            }
        }
        self.stamp(&root);
        let known = &mut self.now[library];
        known.films.clear();
        known.folders.retain(|path, _| path.is_empty());
        self.log.push(format!("{library}: only the root is left"));
    }

    fn change(&mut self) {
        let library = self.random.below(2);
        let open = self.now[library].open_folders();
        let films: Vec<String> = self.now[library]
            .films
            .iter()
            .filter(|film| self.now[library].readable(film))
            .cloned()
            .collect();
        match self.random.below(14) {
            0..=2 => {
                if let Some(folder) = self.random.pick(&open) {
                    self.lock(library, &folder, true);
                }
            }
            3 | 4 => {
                let locked: Vec<String> = self.now[library]
                    .folders
                    .iter()
                    .filter(|(path, folder)| {
                        folder.locked && (path.is_empty() || self.now[library].readable(path))
                    })
                    .map(|(path, _)| path.clone())
                    .collect();
                if let Some(folder) = self.random.pick(&locked) {
                    self.lock(library, &folder, false);
                }
            }
            5 | 6 => self.add_rule(library),
            7 => {
                if let Some(folder) = self.random.pick(&open) {
                    self.remove_rule(library, &folder);
                }
            }
            8 => {
                if let Some(film) = self.random.pick(&films) {
                    std::fs::remove_file(self.path(library, &film)).unwrap();
                    self.touch_folder_of(library, &film);
                    self.log.push(format!("{library}: deleted {film}"));
                    self.now[library].films.remove(&film);
                }
            }
            9 => {
                if let (Some(film), Some(start)) =
                    (self.random.pick(&films), self.random.pick(&open))
                {
                    let folder = self.new_folder(library, &start);
                    let target = self.film_path(library, &folder);
                    std::fs::rename(self.path(library, &film), self.path(library, &target))
                        .unwrap();
                    self.touch_folder_of(library, &film);
                    self.touch_folder_of(library, &target);
                    self.log
                        .push(format!("{library}: moved {film} to {target}"));
                    self.now[library].films.remove(&film);
                    self.now[library].films.insert(target);
                }
            }
            10 => {
                if let Some(start) = self.random.pick(&open) {
                    let folder = self.new_folder(library, &start);
                    self.add_film(library, &folder);
                    self.log.push(format!("{library}: new film in /{folder}"));
                }
            }
            11 | 12 => self.unmount(library),
            _ => {
                if self.now[library].folders.is_empty() {
                    return;
                }
                self.unlock_all(library);
                let root = self.path(library, "");
                std::fs::remove_dir_all(&root).unwrap();
                self.now[library] = Library::default();
                self.log.push(format!("{library}: removed the library"));
                if self.random.below(2) == 0 {
                    self.make_folder(library, "");
                    self.log.push(format!("{library}: empty folder instead"));
                }
            }
        }
        self.stages.push(self.now.clone());
    }

    fn film_checked(&mut self, library: usize) {
        if self.walked[library].is_none() {
            self.walked[library] = Some(self.now[library].clone());
        }
        self.calls += 1;
        let due = self
            .changes_at
            .iter()
            .filter(|at| **at == self.calls)
            .count();
        for _ in 0..due {
            self.log
                .push(format!("during the pass, film {}", self.calls));
            self.change();
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

fn listed(state_path: &Path) -> BTreeSet<String> {
    let Ok(bytes) = std::fs::read(state_path.join(PUBLISH_FILE)) else {
        return BTreeSet::new();
    };
    let items: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    items
        .iter()
        .map(|item| item["rel_path"].as_str().unwrap().to_owned())
        .collect()
}

fn scanner(
    base: &Path,
    world: &Arc<Mutex<World>>,
    passes: &Arc<AtomicUsize>,
    fails: bool,
) -> Scanner {
    let values: HashMap<&str, OsString> = [
        ("DONOR_TOKEN", OsString::from("test-token")),
        ("MOVIES_DIR", base.join("movies").into()),
        ("TV_DIR", base.join("tv").into()),
        ("STATE_DIR", base.join("state").into()),
        ("EXCLUDE_DIRS", OsString::new()),
    ]
    .into_iter()
    .collect();
    let (mut config, _) = Config::from_lookup(&|name| values.get(name).cloned()).unwrap();
    config.probe_fail_retry = Duration::ZERO;
    config.root_missing_grace = Duration::from_secs(3_600);
    let config = Arc::new(config);
    let world = Arc::clone(world);
    let passes = Arc::clone(passes);
    Scanner::new(ScanCtx {
        roots: Roots::open(&config),
        index: SharedIndex::new(),
        state: StateDir::open(&config.state_dir).unwrap(),
        config,
        stop: Stop::new(),
        probe: Box::new(move |_| {
            if fails {
                ProbeOutcome::Failed { at_unix: 0 }
            } else {
                ProbeOutcome::Ok(ProbeMeta::default())
            }
        }),
        begin_pass: Box::new(move || {
            passes.fetch_add(1, Ordering::SeqCst);
        }),
        provider_ids: Box::new(move |root, _, _| {
            let library = usize::from(root.kind() == Kind::Tv);
            world.lock().unwrap().film_checked(library);
            FilmNumbers::default()
        }),
        transfers_in_use: Box::new(|| 0),
        on_published: Box::new(|| {}),
        end_pass: Box::new(|_| {}),
        trigger_distance: TRIGGER_DISTANCE,
        retry_pass: RETRY_PASS,
    })
}

fn check_tree(seed: u64) -> Vec<String> {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let world = Arc::new(Mutex::new(World::new(seed, base)));
    let passes = Arc::new(AtomicUsize::new(0));
    let (first_pass, retry) = {
        let mut world = world.lock().unwrap();
        (world.random.below(4) == 0, world.random.below(3) == 0)
    };
    let retry = retry && !first_pass;
    let mut scanner = scanner(base, &world, &passes, retry);
    if !first_pass {
        assert!(scanner.scan_once().completed());
    }
    let last = listed(&base.join("state"));
    {
        let mut world = world.lock().unwrap();
        for _ in 0..world.random.below(3) {
            if !first_pass {
                world.change();
            }
        }
        world.calls = 0;
        world.changes_at = (0..=world.random.below(2))
            .map(|_| 1 + world.random.below(8))
            .collect();
        world.walked = [Some(world.now[0].clone()), None];
        world.stages = vec![world.now.clone()];
    }
    passes.store(0, Ordering::SeqCst);
    let summary = if retry {
        scanner.retry_failed_probes()
    } else {
        scanner.scan_once()
    };
    let mut world = world.lock().unwrap();
    let list = listed(&base.join("state"));
    let mut faults = Vec::new();
    let nothing_to_do = (retry && last.is_empty())
        || (first_pass && world.now.iter().all(|library| library.folders.is_empty()));
    if !nothing_to_do && (!summary.completed() || passes.load(Ordering::SeqCst) != 1) {
        faults.push(format!("passes: {passes:?}, {summary:?}"));
    }
    let stages = world.stages.clone();
    for library in 0..2 {
        let end = &world.now[library];
        let walked = world.walked[library].as_ref().unwrap_or(end);
        let after_walk: Vec<&Library> = stages
            .iter()
            .skip_while(|stage| !retry && format!("{:?}", stage[library]) != format!("{walked:?}"))
            .map(|stage| &stage[library])
            .collect();
        let always = |test: &dyn Fn(&Library) -> bool| after_walk.iter().all(|stage| test(stage));
        let films: BTreeSet<&String> = last
            .iter()
            .chain(&list)
            .chain(stages.iter().flat_map(|stage| &stage[library].films))
            .filter(|film| {
                film.rsplit('/')
                    .next()
                    .unwrap()
                    .starts_with(["m", "t"][library])
            })
            .collect();
        let alive = films
            .iter()
            .any(|film| (!retry || last.contains(*film)) && always(&|stage| stage.shows(film)));
        for film in films {
            let known = last.contains(film);
            let is_listed = list.contains(film);
            let was_kept = walked.is_lost() && !walked.hides(film);
            if is_listed && end.hides(film) {
                faults.push(format!("hidden film is listed: {film}"));
            }
            if !is_listed
                && known
                && end.is_lost()
                && !after_walk.iter().any(|stage| stage.hides(film))
                && (retry || was_kept || walked.shows(film))
            {
                faults.push(format!("film of a lost library is missing: {film}"));
            }
            if !is_listed && (!retry || known) && always(&|stage| stage.shows(film)) {
                faults.push(format!("readable film is missing: {film}"));
            }
            if is_listed && alive && end.readable(film) && !end.films.contains(film) {
                faults.push(format!("deleted film is listed: {film}"));
            }
        }
    }
    let story = format!(
        "seed {seed}, first_pass={first_pass}, retry={retry}, last={last:?}, list={list:?}, {:#?}",
        world.log
    );
    for library in 0..2 {
        world.unlock_all(library);
    }
    faults
        .into_iter()
        .map(|fault| format!("{fault}\n  {story}"))
        .collect()
}

#[test]
fn list_of_a_pass_with_random_changes_keeps_to_the_rules() {
    let trees = std::env::var("SCAN_TREES")
        .ok()
        .map_or(TREES, |trees| trees.parse().unwrap());
    let next = AtomicU64::new(0);
    let faults = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::SeqCst);
                    if seed >= trees {
                        return;
                    }
                    faults.lock().unwrap().extend(check_tree(seed));
                }
            });
        }
    });
    let faults = faults.into_inner().unwrap();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for fault in &faults {
        *counts.entry(fault.split(':').next().unwrap()).or_default() += 1;
    }
    let shown: Vec<&String> = faults.iter().take(3).collect();
    assert!(faults.is_empty(), "{counts:?}\n{shown:#?}");
}
