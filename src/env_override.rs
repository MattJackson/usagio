//! Detecting a provider token supplied through the environment (which pins the client to it).

/// The env var (if any) whose presence overrides `slug`'s stored login (see
/// `Provider::env_override_var`). When set, any swap we perform is silently
/// ignored by the vendor CLI, so the provider is skipped from auto-swap and the
/// menu shows a disabled "env override active — swap disabled" row.
fn env_override_var_for(slug: &str) -> Option<&'static str> {
    crate::providers::get(slug)?.env_override_var()
}

/// Whether the given provider currently has its env-override active in this
/// process's environment. `#[cfg(test)]` builds also consult a thread-local
/// hook (`set_env_override_hook_for_test`) so tests can toggle overrides
/// deterministically without racing on the real environment.
pub(crate) fn env_override_active(slug: &str) -> bool {
    #[cfg(test)]
    {
        if let Some(v) = env_override_hook_lookup(slug) {
            return v;
        }
    }
    env_override_var_for(slug)
        .map(|var| {
            std::env::var_os(var)
                .map(|s| !s.is_empty())
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

#[cfg(test)]
thread_local! {
    /// Set of slugs to report as env-overridden. `None` means "consult the
    /// real environment", `Some(set)` means "report only these slugs".
    pub(crate) static ENV_OVERRIDE_TEST_HOOK: std::cell::RefCell<Option<std::collections::HashSet<String>>>
        = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn env_override_hook_lookup(slug: &str) -> Option<bool> {
    ENV_OVERRIDE_TEST_HOOK.with(|h| h.borrow().as_ref().map(|s| s.contains(slug)))
}

/// Run `f` with the env-override lookup answering `true` only for `overrides`.
/// Restores the previous state on exit (including a panicking `f`, via `Drop`).
#[cfg(test)]
pub(crate) fn with_env_override_hook<F, R>(overrides: &[&str], f: F) -> R
where
    F: FnOnce() -> R,
{
    struct Guard(Option<std::collections::HashSet<String>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            let prev = self.0.take();
            ENV_OVERRIDE_TEST_HOOK.with(|h| *h.borrow_mut() = prev);
        }
    }
    let prev = ENV_OVERRIDE_TEST_HOOK.with(|h| h.borrow().clone());
    let set: std::collections::HashSet<String> = overrides.iter().map(|s| s.to_string()).collect();
    ENV_OVERRIDE_TEST_HOOK.with(|h| *h.borrow_mut() = Some(set));
    let _g = Guard(prev);
    f()
}

#[cfg(test)]
#[path = "env_override_tests.rs"]
mod tests;
