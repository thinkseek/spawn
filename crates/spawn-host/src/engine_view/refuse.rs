//! Why a writable bind is refused: it would uncover a mask, lie in one, or
//! reach the view's private directory.

use std::path::Path;

use super::bwrap::BwrapView;
use super::contexts::BindContext;
use super::engines::ViewEngine;
use super::paths::paths_overlap;
use super::policy::HomeIsolation;

impl BwrapView {
    /// Why a writable bind of `workspace` or `engine_home` is refused:
    /// it would uncover a mask, lie in one, or reach the view's `private`
    /// directory (see the module's documentation).
    pub(super) fn refuse_binds_for(
        &self,
        engine: Option<ViewEngine>,
        ctx: &BindContext<'_>,
        engine_home: &Path,
    ) -> Result<(), String> {
        let home =
            std::fs::canonicalize(&self.config.home).unwrap_or_else(|_| self.config.home.clone());
        let whitelist = self.config.home_isolation == HomeIsolation::Whitelist;
        let reaches_private = |bound: &Path| paths_overlap(bound, ctx.private);
        if reaches_private(ctx.workspace_src) || reaches_private(ctx.workspace_dest) {
            return Err(format!(
                "the workspace {} overlaps the view's private directory {}",
                ctx.workspace_src.display(),
                ctx.private.display()
            ));
        }
        if let Some(target) = ctx.masked.iter().find(|target| {
            target.starts_with(ctx.workspace_src)
                || paths_overlap(ctx.workspace_dest, target)
                || (ctx.workspace_src.starts_with(target)
                    && (***target != home || self.config.canonical_workspace.is_none()))
        }) {
            return Err(format!(
                "the workspace {} overlaps {}, which the view masks",
                ctx.workspace_src.display(),
                target.display()
            ));
        }
        if self.config.canonical_workspace.is_none()
            && whitelist
            && (ctx.workspace_src.starts_with(&home) || home.starts_with(ctx.workspace_src))
        {
            return Err(format!(
                "the workspace {} overlaps $HOME {}, which the view masks",
                ctx.workspace_src.display(),
                home.display()
            ));
        }
        if engine_home == Path::new("/") || home.starts_with(engine_home) {
            return Err(format!(
                "the engine's home {} holds the user's home",
                engine_home.display()
            ));
        }
        if reaches_private(engine_home) {
            return Err(format!(
                "the engine's home {} overlaps the view's private directory {}",
                engine_home.display(),
                ctx.private.display()
            ));
        }
        let engine_homes = self.canonical_engine_homes_for(engine);
        let allowed_self_homes = self.allowed_self_homes_for(engine);
        if let Some(conflict) = engine_homes.iter().find(|dir| {
            dir.starts_with(engine_home) && !allowed_self_homes.iter().any(|s| s == *dir)
        }) {
            return Err(format!(
                "the engine's home {} overlaps {}, which the view masks",
                engine_home.display(),
                conflict.display()
            ));
        }
        for forbidden in self.forbidden_home_targets_for(engine) {
            if (whitelist
                || matches!(
                    engine,
                    Some(ViewEngine::Claude | ViewEngine::Codex | ViewEngine::Gemini)
                ))
                && paths_overlap(engine_home, &forbidden)
            {
                return Err(format!(
                    "the engine's home {} overlaps {}, which the view masks",
                    engine_home.display(),
                    forbidden.display()
                ));
            }
        }
        let allowed_self = |target: &Path| allowed_self_homes.iter().any(|dir| dir == target);
        let refused = ctx.masked.iter().find(|target| {
            let target_path = target.as_path();
            if target_path == engine_home && allowed_self(target_path) {
                return false;
            }
            target.starts_with(engine_home)
                || (engine_home.starts_with(target)
                    && !engine_homes.iter().any(|dir| dir == **target)
                    && !(whitelist && target_path == home.as_path()))
        });
        if let Some(target) = refused {
            return Err(format!(
                "the engine's home {} overlaps {}, which the view masks",
                engine_home.display(),
                target.display()
            ));
        }
        Ok(())
    }

    pub(super) fn refuse_extra_target(
        path: &Path,
        what: &str,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<(), String> {
        if paths_overlap(path, ctx.private) {
            return Err(format!(
                "{what} {} overlaps the view's private directory {}",
                path.display(),
                ctx.private.display()
            ));
        }
        if let Some(target) = ctx.masked.iter().find(|target| paths_overlap(path, target)) {
            return Err(format!(
                "{what} {} overlaps {}, which the view masks",
                path.display(),
                target.display()
            ));
        }
        if paths_overlap(path, home) {
            return Err(format!(
                "{what} {} lies in or holds the user's home {}",
                path.display(),
                home.display()
            ));
        }
        if paths_overlap(path, ctx.workspace_dest) {
            return Err(format!(
                "{what} {} overlaps workspace mount {}",
                path.display(),
                ctx.workspace_dest.display()
            ));
        }
        Ok(())
    }
}
