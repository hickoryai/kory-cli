use etcetera::{choose_app_strategy, AppStrategy, AppStrategyArgs};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub struct Paths;

/// Project-local folders, newest first: `.kory` is Kory's own; `.goose` is still read for projects set up before it.
pub const PROJECT_DIRS: [&str; 2] = [".kory", ".goose"];

impl Paths {
    /// `<base>/.kory/<sub>`, unless only a legacy `<base>/.goose/<sub>` exists: new content goes to `.kory`, and an
    /// existing goose project keeps using what it already has.
    pub fn project_dir(base: &Path, sub: &str) -> PathBuf {
        let kory = base.join(PROJECT_DIRS[0]).join(sub);
        let goose = base.join(PROJECT_DIRS[1]).join(sub);
        if !kory.exists() && goose.exists() {
            goose
        } else {
            kory
        }
    }

    /// `<base>/<dir>/<sub>` for every project folder, `.kory` first.
    pub fn project_dirs(base: &Path, sub: &str) -> Vec<PathBuf> {
        PROJECT_DIRS
            .iter()
            .map(|dir| base.join(dir).join(sub))
            .collect()
    }

    fn get_dir(dir_type: DirType) -> PathBuf {
        if let Some(base) = Self::path_root() {
            match dir_type {
                DirType::Config => base.join("config"),
                DirType::Data => base.join("data"),
                DirType::State => base.join("state"),
                DirType::Plugins => base.join(".agents").join("plugins"),
                DirType::Agents => base.join(".agents").join("agents"),
                DirType::AgentsHome => base.join(".agents"),
            }
        } else {
            // NOTE: "Block" is kept here for backwards compatibility with existing
            // user config/data directories (e.g. ~/Library/Application Support/Block/goose/).
            // Changing this would orphan existing installations.
            let strategy = choose_app_strategy(AppStrategyArgs {
                top_level_domain: "Block".to_string(),
                author: "Block".to_string(),
                app_name: "goose".to_string(),
            })
            .expect("goose requires a home dir");

            match dir_type {
                DirType::Config => strategy.config_dir(),
                DirType::Data => strategy.data_dir(),
                DirType::State => strategy.state_dir().unwrap_or(strategy.data_dir()),
                DirType::Plugins => strategy.home_dir().join(".agents").join("plugins"),
                DirType::Agents => strategy.home_dir().join(".agents").join("agents"),
                DirType::AgentsHome => strategy.home_dir().join(".agents"),
            }
        }
    }

    pub(crate) fn path_root() -> Option<PathBuf> {
        Self::validated_path_root(std::env::var_os("GOOSE_PATH_ROOT"))
    }

    fn validated_path_root(value: Option<OsString>) -> Option<PathBuf> {
        value.map(PathBuf::from).filter(|path| path.is_absolute())
    }

    pub fn config_dir() -> PathBuf {
        Self::get_dir(DirType::Config)
    }

    pub fn data_dir() -> PathBuf {
        Self::get_dir(DirType::Data)
    }

    pub fn state_dir() -> PathBuf {
        Self::get_dir(DirType::State)
    }

    pub fn plugins_dir() -> PathBuf {
        Self::get_dir(DirType::Plugins)
    }

    pub fn agents_dir() -> PathBuf {
        Self::get_dir(DirType::Agents)
    }

    pub fn agents_home_dir() -> PathBuf {
        Self::get_dir(DirType::AgentsHome)
    }

    pub fn in_agents_home_dir(subpath: &str) -> PathBuf {
        Self::agents_home_dir().join(subpath)
    }

    pub fn in_state_dir(subpath: &str) -> PathBuf {
        Self::state_dir().join(subpath)
    }

    pub fn in_config_dir(subpath: &str) -> PathBuf {
        Self::config_dir().join(subpath)
    }

    pub fn in_data_dir(subpath: &str) -> PathBuf {
        Self::data_dir().join(subpath)
    }
}

enum DirType {
    Config,
    Data,
    State,
    Plugins,
    Agents,
    AgentsHome,
}

#[cfg(test)]
mod tests {
    use super::Paths;
    use std::ffi::OsString;

    #[test]
    fn path_root_requires_an_absolute_path() {
        assert_eq!(Paths::validated_path_root(None), None);
        assert_eq!(Paths::validated_path_root(Some(OsString::new())), None);
        assert_eq!(
            Paths::validated_path_root(Some(OsString::from("relative/root"))),
            None
        );

        let absolute = std::env::current_dir()
            .unwrap()
            .join("nonexistent-goose-root");
        assert_eq!(
            Paths::validated_path_root(Some(absolute.clone().into_os_string())),
            Some(absolute)
        );
    }

    #[test]
    fn project_dir_prefers_kory_and_keeps_an_existing_goose_folder() {
        let project = tempfile::tempdir().unwrap();
        let base = project.path();
        assert_eq!(
            Paths::project_dir(base, "recipes"),
            base.join(".kory/recipes")
        );
        std::fs::create_dir_all(base.join(".goose/recipes")).unwrap();
        assert_eq!(
            Paths::project_dir(base, "recipes"),
            base.join(".goose/recipes")
        );
        std::fs::create_dir_all(base.join(".kory/recipes")).unwrap();
        assert_eq!(
            Paths::project_dir(base, "recipes"),
            base.join(".kory/recipes")
        );
        assert_eq!(
            Paths::project_dirs(base, "recipes"),
            [base.join(".kory/recipes"), base.join(".goose/recipes")]
        );
    }
}
