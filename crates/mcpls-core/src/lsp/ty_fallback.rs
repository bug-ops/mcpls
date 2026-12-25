//! Starting `ty server` in place of pyright when pyright is not installed.

use std::path::Path;

use crate::bridge::WorkspaceRoots;
use crate::config::{
    BuiltinServer, LaunchCommand, LspServerConfig, ServerArgs, ServerCommand, ServerSelection,
};
use crate::lsp::ParentEnv;
use crate::lsp::command_path::{resolve_command, resolve_named};

/// The id a substituted entry is known by when no other server claims it.
pub const TY_SERVER_NAME: &str = "ty";

/// `config` running `ty server` when it is an auto-selected pyright entry,
/// pyright is not on the child's `PATH` and `ty` is, outside every root of
/// `roots`; `None` otherwise.
///
/// Only the command and arguments change.
pub fn select_ty(
    config: &LspServerConfig,
    roots: &WorkspaceRoots,
    parent_env: impl ParentEnv,
) -> Option<LspServerConfig> {
    if config.command.selection() != ServerSelection::Auto
        || !BuiltinServer::Pyright.matches_command(config.command.as_str())
        || resolve_command(config, &parent_env).is_some()
    {
        return None;
    }
    let ty = resolve_named(Path::new(TY_SERVER_NAME), config, &parent_env)?.spawn;
    let ty = std::path::absolute(ty).ok()?;
    // A workspace file, or a link in a workspace directory, must not be chosen for the user.
    let inside = |path: &Path| roots.contains_resolved_prefix(path);
    if inside(&ty) || ty.parent().is_some_and(inside) {
        tracing::warn!(
            server = %config.id(),
            ty = %ty.display(),
            "pyright was not found, and the `ty` on PATH lies inside the workspace"
        );
        return None;
    }
    let command = ServerCommand::new(ty.to_str()?).ok()?;
    tracing::info!(
        server = %config.id(),
        ty = %ty.display(),
        "pyright-langserver was not found; starting `ty server`"
    );
    let mut substituted: LspServerConfig = config.clone();
    substituted.command = LaunchCommand::explicit(command);
    substituted.args = ServerArgs::from_static(&["server"]);
    Some(substituted)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::*;
    use crate::config::{EnvKey, EnvValue};
    use crate::test_support::fake_executable;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        tools: PathBuf,
        roots: WorkspaceRoots,
    }

    /// A workspace root and a directory outside it, both empty.
    fn fixture() -> Fixture {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let (root, tools) = (base.join("ws"), base.join("tools"));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&tools).unwrap();
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&root)).unwrap();
        Fixture {
            _dir: dir,
            root,
            tools,
            roots,
        }
    }

    fn select(mut config: LspServerConfig, path: &Path, fx: &Fixture) -> Option<LspServerConfig> {
        config
            .env
            .insert(
                EnvKey::from_static("PATH"),
                EnvValue::new(path.to_string_lossy()).unwrap(),
            )
            .unwrap();
        select_ty(&config, &fx.roots, |_: &str| None::<OsString>)
    }

    #[test]
    fn ty_replaces_only_an_auto_selected_pyright_that_is_not_installed() {
        let fx = fixture();
        let ty = fake_executable(&fx.tools, "ty", "");

        let substituted = select(LspServerConfig::pyright(), &fx.tools, &fx).unwrap();
        assert_eq!(Path::new(substituted.command.as_str()), ty);
        assert_eq!(substituted.args, ["server"]);

        let mut explicit = LspServerConfig::pyright();
        explicit.command =
            LaunchCommand::explicit(ServerCommand::from_static("pyright-langserver"));
        assert!(select(explicit, &fx.tools, &fx).is_none());
        assert!(select(LspServerConfig::typescript(), &fx.tools, &fx).is_none());

        fake_executable(&fx.tools, "pyright-langserver", "");
        assert!(select(LspServerConfig::pyright(), &fx.tools, &fx).is_none());
    }

    #[test]
    fn ty_inside_the_workspace_is_not_chosen() {
        let fx = fixture();
        let bin = fx.root.join("bin");
        fake_executable(&bin, "ty", "");

        assert!(select(LspServerConfig::pyright(), &bin, &fx).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ty_reached_through_a_link_across_the_workspace_boundary_is_not_chosen() {
        let fx = fixture();
        let inside = fake_executable(&fx.root.join("bin"), "ty", "");
        let outside = fake_executable(&fx.tools.join("real"), "ty", "");

        // A link outside to a file inside, then a link inside to a file outside.
        for (link_dir, target) in [(fx.tools.join("links"), inside), (fx.root.clone(), outside)] {
            std::fs::create_dir_all(&link_dir).unwrap();
            std::os::unix::fs::symlink(target, link_dir.join("ty")).unwrap();

            assert!(select(LspServerConfig::pyright(), &link_dir, &fx).is_none());
        }
    }
}
