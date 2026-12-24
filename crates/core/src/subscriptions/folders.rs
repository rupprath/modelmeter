#![forbid(unsafe_code)]

//! Configuration folders: which ones may be used, when two are the same, and
//! what to suggest for a new subscription.
//!
//! Nothing here looks inside a folder. A folder is created if it is missing;
//! it is never changed or deleted.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

/// The folders the rules refer to.
#[derive(Debug, Clone)]
pub struct Places {
    /// The user's home folder.
    pub home: PathBuf,
    /// ModelMeter's own data folder.
    pub data_dir: PathBuf,
}

impl Places {
    /// The real ones of this user.
    pub fn of_this_user() -> Result<Self> {
        Ok(Self {
            home: dirs::home_dir().context("could not determine the home folder")?,
            data_dir: crate::config::data_dir()?,
        })
    }

    /// The folder Claude Code uses when it is not told another.
    pub fn default_folder(&self) -> PathBuf {
        self.home.join(".claude")
    }
}

/// A form of `path` that is equal for two spellings of the same folder:
/// absolute, without `.`/`..` or a trailing separator, links resolved as far
/// as the path exists, and in lower case on Windows.
pub fn folder_key(path: &Path) -> String {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    let resolved = clean
        .ancestors()
        .find_map(|a| {
            let real = std::fs::canonicalize(a).ok()?;
            let rest = clean.strip_prefix(a).ok()?;
            Some(if rest.as_os_str().is_empty() { real } else { real.join(rest) })
        })
        .unwrap_or(clean);
    let text = resolved.to_string_lossy();
    if cfg!(windows) {
        let text = match text.strip_prefix(r"\\?\UNC\") {
            Some(rest) => format!(r"\\{rest}"),
            None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_string(),
        };
        text.to_lowercase()
    } else {
        text.into_owned()
    }
}

/// Checks a folder the user chose for an additional subscription. Errors are
/// plain sentences. Creates nothing.
pub fn check_folder(raw: &str, places: &Places) -> Result<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("Choose a folder for this subscription.");
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        bail!("The folder must be a full path, such as {}.", example(places).display());
    }
    if path.exists() && !path.is_dir() {
        bail!("There is already a file with this name. Choose another folder.");
    }
    let key = folder_key(&path);
    let default = folder_key(&places.default_folder());
    let home = folder_key(&places.home);
    if key == home {
        bail!(
            "This is your home folder. Choose a folder of its own for this subscription, such as \
             {}.",
            example(places).display()
        );
    }
    if Path::new(&key).parent().is_none() {
        bail!(
            "This is a whole drive. Choose a folder of its own for this subscription, such as {}.",
            example(places).display()
        );
    }
    if Path::new(&key).starts_with(folder_key(&places.data_dir)) {
        bail!("This folder belongs to ModelMeter. Choose one outside ModelMeter's data folder.");
    }
    if key == default {
        bail!(
            "This is the folder of the default Claude Code sign-in. Add the default sign-in \
             instead, or choose another folder."
        );
    }
    if Path::new(&key).starts_with(&default) {
        bail!(
            "This folder is inside the folder of the default Claude Code sign-in. Choose a folder \
             outside it, such as {}.",
            example(places).display()
        );
    }
    if Path::new(&default).starts_with(&key) || Path::new(&home).starts_with(&key) {
        bail!(
            "This folder contains the folder of the default Claude Code sign-in. Choose a folder \
             of its own for this subscription, such as {}.",
            example(places).display()
        );
    }
    Ok(path)
}

/// Creates the folder if it is missing.
pub fn create_folder(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .context("The folder could not be created. Check the path and its permissions.")
}

fn example(places: &Places) -> PathBuf {
    places.home.join(".claude-accounts").join("work")
}

/// Suggests a folder for a new subscription called `name`:
/// `~/.claude-accounts/<name>`, with a number added if a subscription already
/// uses that one (`taken` holds folder keys).
pub fn propose_folder(name: &str, places: &Places, taken: &HashSet<String>) -> PathBuf {
    let base = places.home.join(".claude-accounts");
    let slug = slug(name);
    let first = base.join(&slug);
    std::iter::once(first)
        .chain((2..).map(|n| base.join(format!("{slug}-{n}"))))
        .find(|p| !taken.contains(&folder_key(p)))
        .expect("an endless list has a free name")
}

/// `"Client  Project!"` → `"client-project"`.
fn slug(name: &str) -> String {
    let words: Vec<String> = name
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect();
    let slug: String = words.join("-").chars().take(40).collect();
    let slug = slug.trim_end_matches('-');
    // Names Windows reserves for devices.
    let numbered = |prefix: &str| {
        slug.strip_prefix(prefix).is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
    };
    match slug {
        "" => "account".into(),
        "con" | "prn" | "aux" | "nul" => format!("{slug}-account"),
        _ if numbered("com") || numbered("lpt") => format!("{slug}-account"),
        _ => slug.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A temporary home and data folder, removed on drop.
    pub(crate) struct TempPlaces {
        pub root: PathBuf,
        pub places: Places,
    }

    impl TempPlaces {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "modelmeter-subs-{}-{nanos}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let places = Places { home: root.join("home"), data_dir: root.join("data") };
            std::fs::create_dir_all(&places.home).unwrap();
            std::fs::create_dir_all(&places.data_dir).unwrap();
            Self { root, places }
        }
    }

    impl Drop for TempPlaces {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::TempPlaces;
    use super::*;

    #[test]
    fn spellings_of_one_folder_have_one_key() {
        let t = TempPlaces::new();
        let work = t.places.home.join("work");
        let spellings = [
            t.places.home.join("work").join(""),
            t.places.home.join(".").join("work"),
            t.places.home.join("x").join("..").join("work"),
        ];
        let before = folder_key(&work);
        for s in &spellings {
            assert_eq!(folder_key(s), before, "{}", s.display());
        }
        // The key does not change when the folder comes into being.
        create_folder(&work).unwrap();
        assert_eq!(folder_key(&work), before);
        assert_ne!(folder_key(&t.places.home.join("work2")), before);

        let upper = PathBuf::from(work.to_string_lossy().to_uppercase());
        if cfg!(windows) {
            assert_eq!(folder_key(&upper), before);
            let slashes = PathBuf::from(work.to_string_lossy().replace('\\', "/"));
            assert_eq!(folder_key(&slashes), before);
        }
    }

    #[test]
    fn folder_rules() {
        let t = TempPlaces::new();
        let check = |p: &Path| check_folder(&p.to_string_lossy(), &t.places).map_err(|e| e.to_string());

        let good = t.places.home.join("accounts").join("work");
        assert_eq!(check(&good).unwrap(), good);
        assert!(!good.exists(), "checking creates nothing");
        create_folder(&good).unwrap();
        assert_eq!(check(&good).unwrap(), good, "an existing folder is fine");

        assert!(check(Path::new("work")).unwrap_err().contains("full path"));
        assert!(check(Path::new("  ")).unwrap_err().contains("Choose a folder"));
        let inside = t.places.data_dir.join("sub");
        for bad in [&t.places.data_dir, &inside] {
            assert!(check(bad).unwrap_err().contains("belongs to ModelMeter"));
        }
        // A sibling whose name merely starts the same is fine.
        assert!(check(&t.root.join("data-two")).is_ok());
        assert!(check(&t.places.default_folder()).unwrap_err().contains("default Claude Code sign-in"));
        // The folder of the default sign-in may not be there yet.
        for exists in [false, true] {
            let default = t.places.default_folder();
            if exists {
                create_folder(&default).unwrap();
            }
            for (bad, why) in [
                (default.join("projects"), "inside the folder of the default"),
                (default.join("x").join("..").join("work"), "inside the folder of the default"),
                (t.places.home.clone(), "your home folder"),
                (t.places.home.join("."), "your home folder"),
                (t.root.clone(), "contains the folder of the default"),
                (t.root.ancestors().last().unwrap().into(), "a whole drive"),
            ] {
                let error = check(&bad).unwrap_err();
                assert!(error.contains(why), "{}: {error}", bad.display());
                assert!(error.contains("Choose a folder"), "{error}");
            }
        }
        // Next to it is fine, also with a name that starts the same.
        assert!(check(&t.places.home.join(".claude-accounts").join("work")).is_ok());
        let file = t.places.home.join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(check(&file).unwrap_err().contains("already a file"));
    }

    #[test]
    fn proposals_avoid_folders_in_use() {
        let t = TempPlaces::new();
        let base = t.places.home.join(".claude-accounts");
        let mut taken = HashSet::new();
        let propose = |name: &str, taken: &HashSet<String>| propose_folder(name, &t.places, taken);
        assert_eq!(propose(" Client  Project! ", &taken), base.join("client-project"));
        assert_eq!(propose("Work", &taken), base.join("work"));
        taken.insert(folder_key(&base.join("work")));
        assert_eq!(propose("work", &taken), base.join("work-2"));
        taken.insert(folder_key(&base.join("work-2")));
        assert_eq!(propose("WORK", &taken), base.join("work-3"));

        assert_eq!(propose("../..", &taken), base.join("account"));
        assert_eq!(propose("Con", &taken), base.join("con-account"));
        assert_eq!(propose("com1", &taken), base.join("com1-account"));
        assert!(!base.exists(), "nothing is created");
    }
}
