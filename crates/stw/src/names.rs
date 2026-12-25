//! Names for boards, from the user's `config.toml` and the project files it includes.
//!
//! Read again on each use, as `stw mcp` runs for days. Only these files count, not the
//! current directory, so a name means the same board everywhere.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};

/// Where the names are. The default has none.
#[derive(Clone, Default)]
pub struct Config {
    file: Option<PathBuf>,
    home: Option<PathBuf>,
}

/// The contents of `config.toml`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Local {
    /// Blocks and not a list, so that a script can add one at the end of the file.
    #[serde(default)]
    include: Vec<Include>,
    #[serde(default)]
    boards: Boards,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Include {
    path: PathBuf,
}

/// What names need from a project's `stellwerk.toml`; the rest is for flashing.
#[derive(Deserialize)]
struct Project {
    include: Option<IgnoredAny>,
    #[serde(default)]
    boards: Boards,
}

/// USB serial numbers by name.
type Boards = BTreeMap<String, String>;

struct Entry {
    name: String,
    serial: String,
    file: PathBuf,
}

#[derive(Default)]
pub struct Names {
    /// Of the included files in their order, then of `config.toml`.
    entries: Vec<Entry>,
    config: PathBuf,
    /// The files that were read.
    files: Vec<PathBuf>,
    /// Included files that do not exist.
    missing: Vec<PathBuf>,
}

/// Whether `board` is a serial number; a name cannot have a colon.
pub fn is_serial(board: &str) -> bool {
    board.contains(':')
}

impl Config {
    /// `stellwerk/config.toml` in `$XDG_CONFIG_HOME`, else in `~/.config`. `var` reads an
    /// environment variable; a relative path in it would depend on the current directory.
    pub fn from_env(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let dir = |k| var(k).map(PathBuf::from).filter(|d| d.is_absolute());
        let home = dir("HOME");
        let config = dir("XDG_CONFIG_HOME").or_else(|| Some(home.as_ref()?.join(".config")));
        Self {
            file: config.map(|d| d.join("stellwerk/config.toml")),
            home,
        }
    }

    pub fn load(&self) -> Result<Names, String> {
        let Some(config) = &self.file else {
            return Ok(Names::default());
        };
        let mut names = Names {
            config: config.clone(),
            ..Names::default()
        };
        let Some(local) = read::<Local>(config)? else {
            return Ok(names);
        };
        for i in local.include {
            let path = match (i.path.strip_prefix("~"), &self.home) {
                (Ok(p), Some(home)) => home.join(p),
                (Ok(_), None) => {
                    let (config, path) = (config.display(), i.path.display());
                    return Err(format!("{config}: {path} needs HOME to be set"));
                }
                (Err(_), _) => config.with_file_name(i.path),
            };
            match read::<Project>(&path)? {
                None => names.missing.push(path),
                Some(p) if p.include.is_some() => {
                    let (path, config) = (path.display(), config.display());
                    return Err(format!("{path}: include works only in {config}"));
                }
                Some(p) => names.add(path, p.boards)?,
            }
        }
        names.add(config.clone(), local.boards)?;
        Ok(names)
    }

    /// The board `serial` for a message, with its name if it has one.
    pub fn label(&self, serial: &str) -> String {
        let names = self.load().unwrap_or_default();
        match names.shown(serial) {
            Some(name) => format!("{name} ({serial})"),
            None => serial.into(),
        }
    }
}

impl Names {
    fn add(&mut self, file: PathBuf, boards: Boards) -> Result<(), String> {
        let at = file.display();
        let mut seen = BTreeMap::new();
        for (name, serial) in boards {
            if !valid_name(&name) {
                return Err(format!(
                    "{at}: bad board name {name:?}: want a lowercase letter, then lowercase letters, digits, - or _"
                ));
            }
            if !valid_serial(&serial) {
                return Err(format!(
                    "{at}: {name} is {serial:?}: want a USB serial number as stw discover shows it, like 3C:84:27:00:00:01"
                ));
            }
            // Probably a copied line. Using it could flash the wrong board.
            if let Some(other) = seen.insert(serial.clone(), name.clone()) {
                return Err(format!("{at}: {other} and {name} are both {serial}"));
            }
            self.entries.push(Entry {
                name,
                serial,
                file: file.clone(),
            });
        }
        self.files.push(file);
        Ok(())
    }

    /// The serial number of the board `name`.
    pub fn serial(&self, name: &str) -> Result<&str, String> {
        let config = self.config.display();
        let mut found = self.entries.iter().filter(|e| e.name == name);
        if let Some(e) = found.next() {
            return match found.find(|o| o.serial != e.serial) {
                None => Ok(&e.serial),
                Some(o) => Err(format!(
                    "{name:?} is {} in {} but {} in {}; use the serial number, or give the board another name in {config}",
                    e.serial,
                    e.file.display(),
                    o.serial,
                    o.file.display()
                )),
            };
        }
        if self.config.as_os_str().is_empty() {
            return Err(format!(
                "no board named {name:?}: set HOME or XDG_CONFIG_HOME, or use the serial number from stw discover"
            ));
        }
        if self.files.is_empty() {
            return Err(format!(
                "no board named {name:?}: there is no {config}; use the serial number from stw discover"
            ));
        }
        let mut known: Vec<_> = self.entries.iter().map(|e| &*e.name).collect();
        known.sort();
        known.dedup();
        let mut e = format!("no board named {name:?} in {}; ", list(&self.files));
        match known.is_empty() {
            true => e += "no names there",
            false => e += &format!("known: {}", known.join(", ")),
        }
        if !self.missing.is_empty() {
            e += &format!("; not found: {}", list(&self.missing));
        }
        Err(e)
    }

    /// The name to show for the board `serial`: the first one that works as input.
    pub fn shown(&self, serial: &str) -> Option<&str> {
        let mut names = self.entries.iter().filter(|e| e.serial == serial);
        names
            .find(|e| self.serial(&e.name).is_ok())
            .map(|e| &*e.name)
    }

    /// One line for each included file that does not exist. Its names are left out: a
    /// deleted worktree must not take the other names with it.
    pub fn warnings(&self) -> impl Iterator<Item = String> {
        self.missing.iter().map(|f| {
            let (file, config) = (f.display(), self.config.display());
            format!("warning: {file}, included in {config}, does not exist")
        })
    }
}

fn list(files: &[PathBuf]) -> String {
    let files: Vec<_> = files.iter().map(|f| f.display().to_string()).collect();
    files.join(", ")
}

/// Never a duration, which `--wait` would take for its value, and never a serial number.
fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
}

/// Six pairs of uppercase hex digits: the MAC address, as the chip reports it.
fn valid_serial(serial: &str) -> bool {
    let pair = |p: &str| p.len() == 2 && p.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F'));
    serial.split(':').count() == 6 && serial.split(':').all(pair)
}

/// The contents of `file`, if there is one. Its owner is not checked, unlike that of a file
/// the flash finds by searching: the user named this one.
fn read<T: DeserializeOwned>(file: &Path) -> Result<Option<T>, String> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    toml::from_str(&text)
        .map(Some)
        .map_err(|e| format!("{}: {}", file.display(), e.to_string().trim_end()))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    const S1: &str = "3C:84:27:00:00:01";
    const S2: &str = "3C:84:27:00:00:02";

    /// A home directory for one test, removed at its end.
    pub(crate) struct Home(PathBuf);

    impl Home {
        pub(crate) fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("stw-names-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Home(dir)
        }

        /// Write `text` to `name`; returns its path.
        fn file(&self, name: &str, text: &str) -> String {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path.display().to_string()
        }

        /// Write the user's `config.toml`; returns its path.
        pub(crate) fn config(&self, text: &str) -> String {
            self.file(".config/stellwerk/config.toml", text)
        }

        pub(crate) fn get(&self) -> Config {
            Config::from_env(|k| (k == "HOME").then(|| self.0.clone().into()))
        }

        fn serial(&self, name: &str) -> Result<String, String> {
            self.get().load()?.serial(name).map(Into::into)
        }

        fn shown(&self, serial: &str) -> Option<String> {
            self.get().load().unwrap().shown(serial).map(Into::into)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn config_path() {
        let file = |pairs: &'static [(&str, &str)]| {
            let var = |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.into());
            Config::from_env(var).file
        };
        let in_home = Some("/h/.config/stellwerk/config.toml".into());
        assert_eq!(file(&[("HOME", "/h")]), in_home);
        assert_eq!(file(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "")]), in_home);
        assert_eq!(file(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "x")]), in_home);
        let xdg = file(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")]);
        assert_eq!(xdg, Some("/x/stellwerk/config.toml".into()));
        assert_eq!(file(&[]), None);
    }

    #[test]
    fn names_from_the_config_and_its_includes() {
        let h = Home::new();
        // A path from home, one relative to config.toml, one twice, and a missing one.
        let config = h.config(&format!(
            "[boards]\nmine = \"{S1}\"\nspare = \"3C:84:27:00:00:0A\"\n\
             [[include]]\npath = \"~/a/stellwerk.toml\"\n\
             [[include]]\npath = \"../../b/stellwerk.toml\"\n\
             [[include]]\npath = \"~/gone/stellwerk.toml\"\n\
             [[include]]\npath = \"~/a/stellwerk.toml\"\n"
        ));
        // Mistakes in what flashing needs, and keys of a later version, do not matter.
        let a = format!("bootloader = 3\nlater = 1\n[boards]\nsensor-board = \"{S1}\"\n");
        h.file("a/stellwerk.toml", &a);
        h.file(
            "b/stellwerk.toml",
            &format!("[boards]\nold-name = \"{S1}\"\ndisplay-board = \"{S2}\"\n"),
        );
        for (name, serial) in [
            ("mine", S1),
            ("sensor-board", S1),
            ("old-name", S1),
            ("display-board", S2),
        ] {
            assert_eq!(h.serial(name).unwrap(), serial);
        }
        // The first include wins, then the next ones, then the user's own names.
        assert_eq!(h.shown(S1).unwrap(), "sensor-board");
        assert_eq!(h.shown("3C:84:27:00:00:0A").unwrap(), "spare");
        assert_eq!(h.shown("3C:84:27:00:00:0B"), None);
        assert_eq!(h.get().label(S2), format!("display-board ({S2})"));

        let gone = h.0.join("gone/stellwerk.toml").display().to_string();
        let warnings: Vec<_> = h.get().load().unwrap().warnings().collect();
        let want = format!("warning: {gone}, included in {config}, does not exist");
        assert_eq!(warnings, [want]);
        let e = h.serial("nope").unwrap_err();
        let end = format!(
            "; known: display-board, mine, old-name, sensor-board, spare; not found: {gone}"
        );
        assert!(e.starts_with("no board named \"nope\" in "), "{e}");
        assert!(e.ends_with(&end), "{e}");
    }

    #[test]
    fn a_name_for_two_boards_is_refused() {
        let h = Home::new();
        let include = "[[include]]\npath = \"~/a.toml\"\n[[include]]\npath = \"~/b.toml\"\n";
        let config = h.config(include);
        let a = h.file("a.toml", &format!("[boards]\nsensor-board = \"{S1}\"\n"));
        let text = format!("[boards]\nsensor-board = \"{S2}\"\nother = \"3C:84:27:00:00:03\"\n");
        let b = h.file("b.toml", &text);
        let want = format!(
            "\"sensor-board\" is {S1} in {a} but {S2} in {b}; use the serial number, or give the board another name in {config}"
        );
        assert_eq!(h.serial("sensor-board").unwrap_err(), want);
        assert_eq!(h.shown(S1), None);
        // Other names still work, and a name of one's own solves it.
        assert_eq!(h.serial("other").unwrap(), "3C:84:27:00:00:03");
        h.config(&format!("{include}[boards]\nmine = \"{S2}\"\n"));
        assert_eq!(h.serial("mine").unwrap(), S2);
        assert_eq!(h.shown(S2).unwrap(), "mine");
    }

    #[test]
    fn errors_name_the_file() {
        let h = Home::new();
        let path = h.0.join(".config/stellwerk/config.toml");
        let want = format!(
            "no board named \"x\": there is no {}; use the serial number from stw discover",
            path.display()
        );
        assert_eq!(h.serial("x").unwrap_err(), want);
        let e = Config::default().load().unwrap().serial("x").unwrap_err();
        assert!(e.contains("set HOME or XDG_CONFIG_HOME"), "{e}");

        let config = h.config("");
        let want = format!("no board named \"x\" in {config}; no names there");
        assert_eq!(h.serial("x").unwrap_err(), want);

        let bad_name = |n: &str| {
            format!(
                "bad board name {n:?}: want a lowercase letter, then lowercase letters, digits, - or _"
            )
        };
        let bad_serial = |s: &str| {
            format!("a is {s:?}: want a USB serial number as stw discover shows it, like {S1}")
        };
        for (boards, want) in [
            (
                format!("b = \"{S1}\"\na = \"{S1}\""),
                format!("a and b are both {S1}"),
            ),
            (format!("Sensor = \"{S1}\""), bad_name("Sensor")),
            (format!("10m = \"{S1}\""), bad_name("10m")),
            (format!("\"{S2}\" = \"{S1}\""), bad_name(S2)),
            (format!("\"\" = \"{S1}\""), bad_name("")),
            (
                "a = \"3c:84:27:00:00:01\"".into(),
                bad_serial("3c:84:27:00:00:01"),
            ),
            ("a = \"3C:84\"".into(), bad_serial("3C:84")),
        ] {
            h.config(&format!("[boards]\n{boards}\n"));
            assert_eq!(h.serial("a").unwrap_err(), format!("{config}: {want}"));
        }

        for (text, want) in [
            (
                format!("[boards]\na = \"{S1}\"\na = \"{S2}\""),
                "duplicate key",
            ),
            (
                format!("[boards]\na = {S1}"),
                "string values must be quoted",
            ),
            ("[boards]\na = 3".into(), "expected a string"),
            (
                "bootloader = \"b.bin\"".into(),
                "unknown field `bootloader`",
            ),
        ] {
            h.config(&text);
            let e = h.serial("a").unwrap_err();
            let start = format!("{config}: TOML parse error at line ");
            assert!(e.starts_with(&start) && e.contains(want), "{e}");
        }

        // A broken include stops all names: it could name the same board differently.
        h.config(&format!(
            "[[include]]\npath = \"~/p.toml\"\n[boards]\na = \"{S1}\"\n"
        ));
        let p = h.file("p.toml", "broken");
        let e = h.serial("a").unwrap_err();
        assert!(e.starts_with(&format!("{p}: TOML parse error")), "{e}");
        h.file("p.toml", "[[include]]\npath = \"q.toml\"\n");
        let want = format!("{p}: include works only in {config}");
        assert_eq!(h.serial("a").unwrap_err(), want);
    }
}
