//! Project defaults for a flash, from `stellwerk.toml`.

use std::fs::{File, Metadata};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::IgnoredAny;
use stellwerk_proto::FlashRequest;

const NAME: &str = "stellwerk.toml";

/// What to flash, as the caller gave it. Paths are absolute.
pub struct Image {
    pub elf: PathBuf,
    pub bootloader: Option<PathBuf>,
    pub partitions: Option<PathBuf>,
    pub app_partition: Option<String>,
}

/// The contents of a `stellwerk.toml`. Paths are relative to it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Defaults {
    bootloader: Option<PathBuf>,
    partitions: Option<PathBuf>,
    /// Names for boards, see [`crate::names`]. A mistake in them does not stop a flash.
    #[serde(default, rename = "boards")]
    _boards: IgnoredAny,
}

impl Image {
    /// Take what is missing from the project's `stellwerk.toml`, and return that file if it
    /// was needed. `names` is what the caller calls `bootloader` and `partitions`.
    pub fn request(self, names: [&str; 2]) -> Result<(FlashRequest, Option<PathBuf>), String> {
        let (bootloader, partition_table, file) = match (self.bootloader, self.partitions) {
            (Some(b), Some(p)) => (b, p, None),
            (b, p) => {
                let missing = match (&b, &p) {
                    (None, None) => names.join(" and "),
                    (None, _) => names[0].into(),
                    _ => names[1].into(),
                };
                // SAFETY: geteuid has no preconditions and cannot fail.
                let user = unsafe { libc::geteuid() };
                let (file, d) = find(&self.elf, &missing, user)?;
                let or = |given: Option<PathBuf>, default, key, name| match given {
                    Some(path) => Ok(path),
                    None => resolve(&file, default, key, name),
                };
                let b = or(b, d.bootloader, "bootloader", names[0])?;
                let p = or(p, d.partitions, "partitions", names[1])?;
                (b, p, Some(file))
            }
        };
        let req = FlashRequest {
            elf: self.elf,
            bootloader,
            partition_table,
            app_partition: self.app_partition,
        };
        Ok((req, file))
    }
}

/// The path `file` has for `key`. The daemon would not say where a wrong one came from.
fn resolve(file: &Path, path: Option<PathBuf>, key: &str, name: &str) -> Result<PathBuf, String> {
    let from = file.display();
    let path = path.ok_or_else(|| format!("no {key} in {from}; add it or pass {name}"))?;
    let path = file.with_file_name(path);
    match path.metadata() {
        Ok(_) => Ok(path),
        Err(e) => Err(format!("{key} {} from {from}: {e}", path.display())),
    }
}

/// The first `stellwerk.toml` from the directory of `elf` upward, not past a directory with
/// a `.git`, which is a file in a linked worktree or a submodule.
fn find(elf: &Path, missing: &str, user: u32) -> Result<(PathBuf, Defaults), String> {
    let dir = search_dir(elf).map_err(|e| format!("{}: {e}", elf.display()))?;
    let mut last = &*dir;
    for d in dir.ancestors() {
        last = d;
        let file = d.join(NAME);
        if let Some(text) = read(&file, missing, user)? {
            let defaults = toml::from_str(&text)
                .map_err(|e| format!("{}: {}", file.display(), e.to_string().trim_end()))?;
            return Ok((file, defaults));
        }
        if d.join(".git").exists() {
            break;
        }
    }
    Err(format!(
        "no {NAME} from {} up to {}; pass {missing}",
        dir.display(),
        last.display()
    ))
}

/// The text of `file`, if there is one. It has to belong to `user` or root: in a shared
/// directory such as `/tmp`, anyone could put one.
fn read(file: &Path, missing: &str, user: u32) -> Result<Option<String>, String> {
    let name = file.display();
    let error = |e: io::Error| format!("{name}: {e}");
    let check = |m: &Metadata| match [user, 0].contains(&m.uid()) {
        true => Ok(()),
        false => Err(format!("{name} belongs to another user; pass {missing}")),
    };
    // Before opening it. Of a symlink, the link itself: paths are relative to where it is.
    match file.symlink_metadata() {
        Ok(m) => check(&m)?,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(e)),
    }
    // It may have been replaced since. Opening a FIFO would wait for a writer.
    let mut options = File::options();
    let opened = options.read(true).custom_flags(libc::O_NONBLOCK).open(file);
    let mut opened = opened.map_err(error)?;
    let m = opened.metadata().map_err(error)?;
    check(&m)?;
    if !m.is_file() {
        return Err(format!("{name} is not a regular file"));
    }
    let mut text = String::new();
    opened.read_to_string(&mut text).map_err(error)?;
    Ok(Some(text))
}

/// The directory of `elf`, without `..`: above `a/../b` is not `a`. Symlinks after the last
/// `..` stay, so a linked target directory still leads to its project.
fn search_dir(elf: &Path) -> io::Result<PathBuf> {
    let dir = elf.parent().unwrap_or(elf);
    match dir.ancestors().find(|d| d.ends_with("..")) {
        Some(up) => Ok(up.canonicalize()?.join(dir.strip_prefix(up).unwrap_or(dir))),
        None => Ok(dir.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;

    use super::*;

    const NAMES: [&str; 2] = ["--bootloader", "--partitions"];

    /// A directory for one test, removed at its end. Has a `.git`, so that a search never
    /// leaves it.
    struct Dir(PathBuf);

    impl Dir {
        fn new(test: &str) -> Self {
            let name = format!("stw-defaults-{test}-{}", std::process::id());
            let dir = std::env::temp_dir().canonicalize().unwrap().join(name);
            let _ = fs::remove_dir_all(&dir);
            let d = Dir(dir);
            d.file(".git/HEAD", "");
            d
        }

        fn file(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        /// The `stellwerk.toml` for the ELF `elf`, or the error.
        fn find(&self, elf: &str) -> Result<PathBuf, String> {
            self.find_as(elf, self.0.metadata().unwrap().uid())
        }

        fn find_as(&self, elf: &str, user: u32) -> Result<PathBuf, String> {
            find(&self.0.join(elf), "--bootloader", user).map(|(file, _)| file)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn only_elf(elf: PathBuf) -> Image {
        Image {
            elf,
            bootloader: None,
            partitions: None,
            app_partition: None,
        }
    }

    #[test]
    fn search_goes_up_to_the_repository() {
        let d = Dir::new("search");
        let root = d.file(NAME, "");
        let inner = d.file("app/stellwerk.toml", "");
        d.file("elsewhere/debug/a.elf", "");
        assert_eq!(d.find("a.elf").unwrap(), root);
        assert_eq!(d.find("lib/target/debug/a.elf").unwrap(), root);
        assert_eq!(d.find("app/target/debug/a.elf").unwrap(), inner);

        // Above `app/..` is not `app`.
        assert_eq!(d.find("app/../elsewhere/debug/a.elf").unwrap(), root);
        std::os::unix::fs::symlink(d.0.join("elsewhere"), d.0.join("app/linked")).unwrap();
        assert_eq!(d.find("app/linked/debug/a.elf").unwrap(), inner);
        assert_eq!(
            d.find("elsewhere/../app/linked/debug/a.elf").unwrap(),
            inner
        );

        // Another repository: `.git` is a directory, or a file in a linked worktree.
        for (repo, git) in [("clone", ".git/HEAD"), ("worktree", ".git")] {
            d.file(&format!("{repo}/{git}"), "gitdir: /elsewhere\n");
            let top = d.0.join(repo);
            let want = format!(
                "no stellwerk.toml from {0}/target up to {0}; pass --bootloader",
                top.display()
            );
            assert_eq!(d.find(&format!("{repo}/target/a.elf")).unwrap_err(), want);
            let own = d.file(&format!("{repo}/stellwerk.toml"), "");
            assert_eq!(d.find(&format!("{repo}/target/a.elf")).unwrap(), own);
        }
    }

    #[test]
    fn a_file_of_another_user_is_refused() {
        let d = Dir::new("owner");
        let file = d.file(NAME, "");
        let me = file.metadata().unwrap().uid();
        if me == 0 {
            return; // Files of root are for everyone.
        }
        assert_eq!(d.find_as("a.elf", me).unwrap(), file);
        let want = format!(
            "{} belongs to another user; pass --bootloader",
            file.display()
        );
        assert_eq!(d.find_as("a.elf", me + 1).unwrap_err(), want);

        // Refused before it is opened: one that cannot be read, and a FIFO without a writer.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o0)).unwrap();
        assert_eq!(d.find_as("a.elf", me + 1).unwrap_err(), want);
        fs::remove_file(&file).unwrap();
        let mkfifo = std::process::Command::new("mkfifo").arg(&file).status();
        assert!(mkfifo.unwrap().success());
        assert_eq!(d.find_as("a.elf", me + 1).unwrap_err(), want);
        let e = d.find_as("a.elf", me).unwrap_err();
        assert!(e.ends_with("is not a regular file"), "{e}");

        // A link to a file of root, which alone would be accepted.
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", &file).unwrap();
        assert_eq!(d.find_as("a.elf", me + 1).unwrap_err(), want);
        let e = d.find_as("a.elf", me).unwrap_err();
        assert!(e.contains("TOML parse error"), "{e}");
    }

    #[test]
    fn given_values_win() {
        let d = Dir::new("given");
        let elf = d.file("target/a.elf", "");
        let boot = d.file("boot/b.bin", "");
        let table = d.file("table.csv", "");
        let text = "bootloader = \"boot/b.bin\"\npartitions = \"table.csv\"\n";
        let file = d.file(NAME, text);

        let (req, from) = only_elf(elf.clone()).request(NAMES).unwrap();
        assert_eq!((&req.bootloader, &req.partition_table), (&boot, &table));
        assert_eq!((req.app_partition, from), (None, Some(file.clone())));

        // A default that is not used may be wrong.
        fs::remove_file(&boot).unwrap();
        let image = Image {
            bootloader: Some("/fw/b.bin".into()),
            ..only_elf(elf.clone())
        };
        let (req, from) = image.request(NAMES).unwrap();
        assert_eq!(req.bootloader, Path::new("/fw/b.bin"));
        assert_eq!((req.partition_table, from), (table, Some(file)));

        // Nor do the names for boards matter, right or wrong.
        d.file(NAME, &format!("{text}[boards]\nsensor-board = 3\n"));
        d.file("boot/b.bin", "");
        assert!(only_elf(elf.clone()).request(NAMES).is_ok());

        // With everything given, not even a broken file matters.
        d.file(NAME, "broken");
        let image = Image {
            elf: elf.clone(),
            bootloader: Some("/fw/b.bin".into()),
            partitions: Some("/fw/t.csv".into()),
            app_partition: Some("ota_1".into()),
        };
        let (req, from) = image.request(NAMES).unwrap();
        let want = json!({"elf": elf, "bootloader": "/fw/b.bin",
                          "partition_table": "/fw/t.csv", "app_partition": "ota_1"});
        assert_eq!((serde_json::to_value(req).unwrap(), from), (want, None));
    }

    #[test]
    fn errors_name_the_value_and_the_file() {
        let d = Dir::new("errors");
        let dir = d.0.display();
        let elf = d.file("a.elf", "");
        let error = || only_elf(elf.clone()).request(NAMES).unwrap_err();
        let want = format!("no stellwerk.toml from {dir} up to {dir}; pass ");
        assert_eq!(error(), want + "--bootloader and --partitions");

        d.file(NAME, "");
        let want = format!("no bootloader in {dir}/stellwerk.toml; add it or pass --bootloader");
        assert_eq!(error(), want);
        d.file(NAME, "bootloader = \"b.bin\"");
        let want = format!("bootloader {dir}/b.bin from {dir}/stellwerk.toml: No such file");
        assert!(error().starts_with(&want), "{}", error());
        d.file("b.bin", "");
        let want = format!("no partitions in {dir}/stellwerk.toml; add it or pass --partitions");
        assert_eq!(error(), want);

        for (text, want) in [
            ("bootloader = 3", "expected path string"),
            ("app_partition = \"ota_0\"", "unknown field `app_partition`"),
            ("bootloader = b.bin", "string values must be quoted"),
        ] {
            d.file(NAME, text);
            let e = error();
            let start = format!("{dir}/stellwerk.toml: TOML parse error at line 1, column ");
            assert!(e.starts_with(&start) && e.contains(want), "{e}");
        }
    }
}
