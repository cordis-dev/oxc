//! fork(cordis-dev): keeps module resolution, config `extends` and the pruning of suppressions inside the
//! linted repository.
//!
//! Imports, `package.json`, `tsconfig.json`, `.oxlintrc.json` and `oxlint-suppressions.json` come from
//! untrusted repositories and can name any path. Opening a network path can send the login of the
//! current user to its server, so a path is refused before the file system sees it. Links can still be
//! followed: CodeFactor removes links that leave the repository. Only the path they lead to is checked
//! again.

use std::{
    borrow::Cow,
    cell::RefCell,
    env, io, iter,
    marker::PhantomData,
    path::{self, Component, Path, PathBuf},
};

use oxc_resolver::{
    FileMetadata, FileSystem, FileSystemOs, Resolution, ResolveError, ResolveOptions,
    ResolverGeneric, TsconfigDiscovery,
};

use crate::ConfigBuilderError;

thread_local! {
    static EXTENDS_ROOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Puts the previous root back when dropped.
#[must_use]
pub struct ExtendsRootGuard {
    previous: Option<PathBuf>,
    /// The root belongs to this thread, so the guard must be dropped on it.
    _not_send: PhantomData<*const ()>,
}

impl Drop for ExtendsRootGuard {
    fn drop(&mut self) {
        EXTENDS_ROOT.set(self.previous.take());
    }
}

/// Makes `check_config_extends` use `root`, or the current directory without one.
///
/// A config is built on the calling thread, so upstream functions do not have to pass the root along.
pub fn set_extends_root(root: Option<&Path>) -> ExtendsRootGuard {
    let previous = EXTENDS_ROOT.replace(root.map(Path::to_path_buf));
    ExtendsRootGuard { previous, _not_send: PhantomData }
}

/// Refuses an `extends` path outside the root from `set_extends_root`. Must run before anything opens
/// the path.
pub fn check_config_extends(path: &Path) -> Result<(), ConfigBuilderError> {
    EXTENDS_ROOT
        .with_borrow(Clone::clone)
        .map_or_else(env::current_dir, Ok)
        .and_then(|root| ConfinedFileSystem::in_directory(&root).check_before_opening(path))
        .map_err(|error| ConfigBuilderError::InvalidConfigFile {
            file: path.display().to_string(),
            reason: error.to_string(),
        })
}

pub struct Resolver {
    inner: ResolverGeneric<ConfinedFileSystem>,
    /// Shares its cache with `inner`, so a file that needed it skips the tsconfig from then on.
    without_tsconfig: ResolverGeneric<ConfinedFileSystem>,
    file_system: ConfinedFileSystem,
}

impl Resolver {
    /// The resolver follows links itself and can return a path that `ConfinedFileSystem` refused, so
    /// the result is checked too.
    pub fn resolve_file(&self, file: &Path, specifier: &str) -> Result<Resolution, ResolveError> {
        let resolution = match self.inner.resolve_file(file, specifier) {
            // The resolver skips an unreadable tsconfig that it found itself, but not a given one.
            Err(ResolveError::TsconfigLoadFailed { source, .. })
                if matches!(*source, ResolveError::IOError(_)) =>
            {
                self.without_tsconfig.resolve_file(file, specifier)
            }
            // A refused `extends` that names a package or a drive path looks the same as a missing one.
            Err(ResolveError::TsconfigNotFound(_)) => {
                self.without_tsconfig.resolve_file(file, specifier)
            }
            result => result,
        }?;
        self.file_system.check_inside(resolution.path())?;
        Ok(resolution)
    }
}

#[derive(Clone)]
pub struct ConfinedFileSystem {
    /// The working directory as given, without `\\?\`, and with its links resolved.
    roots: Vec<PathBuf>,
    /// The tsconfig given by the user. It is trusted and can be outside, but the paths in it cannot.
    tsconfig: Option<PathBuf>,
}

impl ConfinedFileSystem {
    pub fn in_directory(root: &Path) -> Self {
        // Every path is inside an empty root.
        if root.as_os_str().is_empty() {
            return Self { roots: vec![], tsconfig: None };
        }
        let mut roots = vec![root.to_path_buf()];
        let real_root = root.canonicalize().ok();
        for root in iter::once(root).chain(real_root.as_deref()).map(without_verbatim_prefix) {
            if !roots.iter().any(|known| known == root) {
                roots.push(root.to_path_buf());
            }
        }
        Self { roots, tsconfig: None }
    }

    pub fn into_resolver(mut self, options: ResolveOptions) -> Resolver {
        if let Some(TsconfigDiscovery::Manual(tsconfig)) = &options.tsconfig {
            self.tsconfig = Some(tsconfig.config_file.clone());
        }
        let options_without_tsconfig = ResolveOptions { tsconfig: None, ..options.clone() };
        let inner = ResolverGeneric::new_with_file_system(self.clone(), options);
        Resolver {
            without_tsconfig: inner.clone_with_options(options_without_tsconfig),
            inner,
            file_system: self,
        }
    }

    fn is_given_tsconfig(&self, path: &Path) -> bool {
        self.tsconfig.as_deref() == Some(path)
    }

    fn check_inside(&self, path: &Path) -> io::Result<()> {
        let is_inside = normalized_components(path).is_some_and(|components| {
            self.roots.iter().any(|root| {
                let mut components = components.iter().copied();
                root.components().all(|expected| components.next() == Some(expected))
            })
        });
        if is_inside {
            Ok(())
        } else {
            // Not `NotFound`: one missing `extends` or `references` file in a tsconfig makes every import
            // fail, while the resolver skips a tsconfig that it has no permission to read.
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "path is outside the working directory",
            ))
        }
    }

    /// Must run before anything opens the path.
    pub fn check_before_opening(&self, path: &Path) -> io::Result<()> {
        // Unlike `canonicalize`, `absolute` does not open the path.
        self.check_inside(&path::absolute(path)?)?;
        match path.canonicalize() {
            Ok(real_path) => self.check_inside(without_verbatim_prefix(&real_path)),
            // Windows can open some files whose real path it cannot find. The error kind does not tell
            // them apart: on a volume without a drive letter it is `NotFound`.
            Err(error) if path.exists() => Err(error),
            // Opening the file reports the error.
            Err(_) => Ok(()),
        }
    }

    /// Returns the path to open when `path` is inside the root.
    fn inside<'a>(&self, path: &'a Path) -> io::Result<Cow<'a, Path>> {
        self.check_inside(path)?;
        Ok(path_to_open(path))
    }

    /// The resolver checks whether each parent folder is a link, so the folders above the root stay visible.
    /// Returns the path to open. The given tsconfig and the folders above the root are opened as given.
    fn inside_or_above<'a>(&self, path: &'a Path) -> io::Result<Cow<'a, Path>> {
        if self.is_given_tsconfig(path) || self.roots.iter().any(|root| root.starts_with(path)) {
            Ok(Cow::Borrowed(path))
        } else {
            self.inside(path)
        }
    }
}

impl FileSystem for ConfinedFileSystem {
    /// Required by the trait. Without a root, every path is refused.
    fn new() -> Self {
        Self { roots: vec![], tsconfig: None }
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        FileSystemOs.read(&self.inside(path)?)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        if self.is_given_tsconfig(path) {
            return FileSystemOs.read_to_string(path);
        }
        FileSystemOs.read_to_string(&self.inside(path)?)
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        FileSystemOs.metadata(&self.inside_or_above(path)?)
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        FileSystemOs.symlink_metadata(&self.inside_or_above(path)?)
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        FileSystemOs.read_link(&self.inside_or_above(path)?)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let real_path = FileSystemOs.canonicalize(&self.inside(path)?)?;
        self.check_inside(without_verbatim_prefix(&real_path))?;
        Ok(real_path)
    }
}

/// The path to give to the operating system after `check_inside` accepted `path`.
///
/// Unix follows a link before it applies `..`, so a link inside the root, followed by `..`, would lead
/// outside it. There, the path that was checked is opened: the one with `..` already applied. Windows
/// applies `..` first, as `check_inside` does, and its paths must not be rebuilt (see
/// `normalized_components`).
fn path_to_open(path: &Path) -> Cow<'_, Path> {
    if cfg!(windows) || !path.components().any(|component| component == Component::ParentDir) {
        return Cow::Borrowed(path);
    }
    match normalized_components(path) {
        Some(components) => Cow::Owned(components.into_iter().collect()),
        None => Cow::Borrowed(path),
    }
}

/// Resolves `.` and `..` without touching the file system. `None` when `..` goes above the top folder.
///
/// Must not build a `PathBuf`: after `\\?\`, `C:/folder` is a single name, and pushing it would replace
/// the whole path, including a network prefix.
fn normalized_components(path: &Path) -> Option<Vec<Component<'_>>> {
    let mut normalized = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(normalized.pop(), Some(Component::Normal(_))) {
                    return None;
                }
            }
            _ => normalized.push(component),
        }
    }
    Some(normalized)
}

/// `canonicalize` returns `\\?\C:\folder` on Windows, while the resolver uses `C:\folder`.
fn without_verbatim_prefix(path: &Path) -> &Path {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(text) if text.as_bytes().get(1) == Some(&b':') => Path::new(text),
        _ => path,
    }
}

#[cfg(test)]
mod test {
    use std::{
        env, fs,
        path::{self, Path, PathBuf},
        process,
        sync::mpsc,
    };

    use cow_utils::CowUtils;
    use oxc_resolver::{
        FileSystem, ResolveOptions, TsconfigDiscovery, TsconfigOptions, TsconfigReferences,
    };

    use super::{ConfinedFileSystem, check_config_extends, set_extends_root};
    use crate::{
        ConfigBuilderError, ConfigStoreBuilder, ExternalPluginStore, Oxlintrc,
        suppression::SuppressionManager,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = env::temp_dir().join(format!("oxc-confined-{name}-{}", process::id()));
            // A killed run can leave a folder behind, and its process id can be used again.
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn resolve(root: &Path, specifier: &str) -> bool {
        resolve_with(root, TsconfigDiscovery::Auto, specifier)
    }

    fn resolve_with_tsconfig(root: &Path, config_file: &Path, specifier: &str) -> bool {
        let options = TsconfigOptions {
            config_file: config_file.to_path_buf(),
            references: TsconfigReferences::Auto,
        };
        resolve_with(root, TsconfigDiscovery::Manual(options), specifier)
    }

    fn resolve_with(root: &Path, tsconfig: TsconfigDiscovery, specifier: &str) -> bool {
        let resolver = ConfinedFileSystem::in_directory(root).into_resolver(ResolveOptions {
            tsconfig: Some(tsconfig),
            ..ResolveOptions::default()
        });
        resolver.resolve_file(&root.join("src").join("a.ts"), specifier).is_ok()
    }

    #[test]
    fn resolves_only_inside_the_root() {
        let temp = TempDir::new("imports");
        let root = temp.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("shared")).unwrap();
        // A sibling whose name starts with the name of the root must stay outside.
        fs::create_dir_all(temp.path().join("repo-other")).unwrap();
        for file in
            ["repo/src/a.ts", "repo/src/b.js", "repo/shared/c.js", "outside.js", "repo-other/d.js"]
        {
            fs::write(temp.path().join(file), "").unwrap();
        }

        assert!(resolve(&root, "./b"));
        assert!(resolve(&root, "../shared/c.js"));
        assert!(resolve(&root, "../src/../shared/./c.js"));
        assert!(resolve(&root, root.join("shared").join("c.js").to_str().unwrap()));

        assert!(!resolve(&root, "../../outside.js"));
        assert!(!resolve(&root, "../../repo-other/d.js"));
        assert!(!resolve(&root, temp.path().join("outside.js").to_str().unwrap()));
    }

    #[test]
    fn ignores_tsconfig_and_package_json_paths_outside_the_root() {
        let temp = TempDir::new("redirects");
        let root = temp.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        for file in ["repo/src/a.ts", "repo/src/b.js", "outside.js"] {
            fs::write(temp.path().join(file), "").unwrap();
        }
        let target = serde_json::to_string(root.join("src/b.js").to_str().unwrap()).unwrap();
        let paths = format!(r#"{{"compilerOptions":{{"paths":{{"alias":[{target}]}}}}}}"#);
        fs::write(
            root.join("package.json"),
            r##"{"main":"../outside.js","imports":{"#in":"./src/b.js"}}"##,
        )
        .unwrap();

        fs::write(root.join("tsconfig.base.json"), &paths).unwrap();
        fs::write(root.join("tsconfig.json"), r#"{"extends":"./tsconfig.base.json"}"#).unwrap();
        assert!(resolve(&root, "alias"));
        assert!(resolve(&root, "#in"));
        assert!(!resolve(&root, ".."));

        fs::write(temp.path().join("tsconfig.out.json"), &paths).unwrap();
        fs::write(root.join("tsconfig.json"), r#"{"extends":"../tsconfig.out.json"}"#).unwrap();
        assert!(!resolve(&root, "alias"));
        assert!(resolve(&root, "./b"));

        let references = r#"{"references":[{"path":"../tsconfig.out.json"}]}"#;
        fs::write(root.join("tsconfig.json"), references).unwrap();
        assert!(resolve(&root, "./b"));
    }

    #[test]
    fn reads_the_given_tsconfig_outside_the_root_but_not_its_extends() {
        let temp = TempDir::new("tsconfig");
        let root = temp.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        for file in ["repo/src/a.ts", "repo/src/b.js", "outside.js"] {
            fs::write(temp.path().join(file), "").unwrap();
        }
        let given = temp.path().join("tsconfig.json");
        let given_relative = root.join("..").join("tsconfig.json");
        let paths =
            r#"{"compilerOptions":{"paths":{"in":["./repo/src/b.js"],"out":["./outside.js"]}}}"#;

        fs::write(&given, paths).unwrap();
        for config_file in [&given, &given_relative] {
            assert!(resolve_with_tsconfig(&root, config_file, "./b"));
            assert!(resolve_with_tsconfig(&root, config_file, "in"));
            assert!(!resolve_with_tsconfig(&root, config_file, "out"));
        }

        fs::write(temp.path().join("tsconfig.base.json"), paths).unwrap();
        fs::write(&given, r#"{"extends":"./tsconfig.base.json"}"#).unwrap();
        assert!(resolve_with_tsconfig(&root, &given, "./b"));
        assert!(!resolve_with_tsconfig(&root, &given, "in"));
    }

    #[test]
    fn skips_a_tsconfig_that_extends_a_package_or_drive_path_outside_the_root() {
        let temp = TempDir::new("tsconfig-package");
        let root = temp.path().join("repo");
        let package = temp.path().join("node_modules").join("base");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&package).unwrap();
        for file in ["repo/src/a.ts", "repo/src/b.js"] {
            fs::write(temp.path().join(file), "").unwrap();
        }
        let package_tsconfig = package.join("tsconfig.json");
        fs::write(&package_tsconfig, "{}").unwrap();

        let tsconfig = root.join("tsconfig.json");
        for extends in ["base/tsconfig.json", package_tsconfig.to_str().unwrap()] {
            let extends = serde_json::to_string(extends).unwrap();
            fs::write(&tsconfig, format!(r#"{{"extends":{extends}}}"#)).unwrap();
            assert!(resolve(&root, "./b"), "{extends}");
            assert!(resolve_with_tsconfig(&root, &tsconfig, "./b"), "{extends}");
        }
    }

    #[test]
    fn refuses_every_path_when_the_root_is_empty() {
        let file_system = ConfinedFileSystem::in_directory(Path::new(""));
        let inside = env::temp_dir().join("a.js");
        for path in [inside.as_path(), Path::new("a.js"), Path::new(r"\\host\share\a.js")] {
            assert!(file_system.check_inside(path).is_err(), "{}", path.display());
        }
    }

    #[cfg(windows)]
    #[test]
    fn accepts_both_spellings_of_a_verbatim_root() {
        let file_system = ConfinedFileSystem::in_directory(Path::new(r"\\?\C:\repo"));
        for path in [r"\\?\C:\repo\a.js", r"C:\repo\a.js"] {
            assert!(file_system.check_inside(Path::new(path)).is_ok(), "{path}");
        }
        for path in [
            r"\\?\C:\other\a.js",
            r"\\?\C:\repo\..\a.js",
            r"\\?\UNC\host\share\C:\repo\a.js",
            r"\\host\share\repo\a.js",
        ] {
            assert!(file_system.check_inside(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn refuses_links_that_resolve_outside_the_root() {
        #[cfg(unix)]
        use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
        #[cfg(windows)]
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let temp = TempDir::new("links");
        let root = temp.path().join("repo");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        for file in ["repo/src/a.ts", "repo/src/b.js", "outside.js"] {
            fs::write(temp.path().join(file), "").unwrap();
        }
        // What `up/../outside.js` names once `..` is applied before the link is followed.
        fs::write(src.join("outside.js"), "inside").unwrap();
        let links = symlink_file(src.join("b.js"), src.join("in.js"))
            .and_then(|()| symlink_file(temp.path().join("outside.js"), src.join("out.js")))
            .and_then(|()| symlink_dir(&root, src.join("up")));
        if cfg!(windows) && links.is_err() {
            return; // Creating links on Windows needs a privilege.
        }
        links.unwrap();

        assert!(resolve(&root, "./in.js"));
        assert!(!resolve(&root, "./out.js"));
        // The link stays inside the root, but `..` after it does not.
        let parent_of_link = src.join("up").join("..").join("outside.js");
        assert!(!resolve(&root, parent_of_link.to_str().unwrap()));

        let file_system = ConfinedFileSystem::in_directory(&root);
        // Unix would follow the link first and open the file above the root.
        assert_eq!(file_system.read(&parent_of_link).unwrap(), b"inside");
        assert!(file_system.check_before_opening(&src.join("in.js")).is_ok());
        assert!(file_system.check_before_opening(&src.join("out.js")).is_err());
    }

    #[test]
    fn refuses_config_extends_outside_the_current_directory() {
        let temp = TempDir::new("extends");
        let outside = temp.path().join("base.json");
        fs::write(&outside, "{}").unwrap();

        let result = ConfigStoreBuilder::from_oxlintrc(
            true,
            Oxlintrc { extends: vec![outside], ..Oxlintrc::default() },
            None,
            &mut ExternalPluginStore::default(),
            None,
        );
        let Err(ConfigBuilderError::InvalidConfigFile { reason, .. }) = result else {
            panic!("expected the config to be refused");
        };
        assert_eq!(reason, "path is outside the working directory");
    }

    #[test]
    fn checks_config_extends_against_the_given_root() {
        let temp = TempDir::new("extends-root");
        let in_given_root = temp.path().join("base.json");
        let in_current_directory = env::current_dir().unwrap().join("Cargo.toml");

        let given_root = set_extends_root(Some(temp.path()));
        assert!(check_config_extends(&in_given_root).is_ok());
        assert!(check_config_extends(&in_current_directory).is_err());

        let no_root = set_extends_root(None);
        assert!(check_config_extends(&in_given_root).is_err());
        assert!(check_config_extends(&in_current_directory).is_ok());

        drop(no_root);
        assert!(check_config_extends(&in_given_root).is_ok());
        drop(given_root);
        assert!(check_config_extends(&in_given_root).is_err());
    }

    #[test]
    fn pruning_suppressions_does_not_open_paths_outside_the_root() {
        let temp = TempDir::new("suppressions");
        let file = temp.path().join("oxlint-suppressions.json");
        let rules = r#"{"no-debugger":{"count":1}}"#;
        fs::write(&file, format!(r#"{{"missing.js":{rules},"../missing.js":{rules}}}"#)).unwrap();

        let mut manager =
            SuppressionManager::load(temp.path(), "oxlint-suppressions.json", false, true);
        let (sender, _receiver) = mpsc::channel();
        manager.finalize(manager.build_diff(), &sender, temp.path()).unwrap();

        let pruned = fs::read_to_string(&file).unwrap();
        // Neither file exists. Only a path that was not opened is kept.
        assert!(pruned.contains(r#""../missing.js""#));
        assert!(!pruned.contains(r#""missing.js""#));
    }

    #[test]
    fn refuses_network_and_device_paths() {
        // Not the temp folder itself: on Unix these are relative paths, and the repository can be in it.
        let temp = TempDir::new("network");
        let root = temp.path();
        let file_system = ConfinedFileSystem::in_directory(root);
        // After `\\?\`, only `\` separates folders, so `C:/folder/a.js` is a single name.
        let root_as_name = root.to_str().unwrap().cow_replace('\\', "/");
        let path_with_root_as_name = format!(r"\\?\UNC\host\share\{root_as_name}/a.js");

        for path in [
            "//host/share/a.js",
            r"\\host\share\a.js",
            r"\\?\UNC\host\share\a.js",
            path_with_root_as_name.as_str(),
            r"\\.\pipe\a",
            "/a.js",
        ] {
            let path = Path::new(path);
            // First, so that a broken check fails here, before anything opens the path.
            assert!(file_system.check_inside(path).is_err(), "{}", path.display());
            assert!(file_system.inside_or_above(path).is_err(), "{}", path.display());
            let absolute_path = path::absolute(path).unwrap();
            assert!(file_system.check_inside(&absolute_path).is_err(), "{}", path.display());

            assert!(file_system.check_before_opening(path).is_err());
            assert!(file_system.read(path).is_err());
            assert!(file_system.metadata(path).is_err());
            assert!(file_system.canonicalize(path).is_err());
            assert_eq!(
                file_system.symlink_metadata(path).unwrap_err().to_string(),
                "path is outside the working directory"
            );
        }
    }
}
