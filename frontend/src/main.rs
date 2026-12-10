mod actions;
mod app;
mod appearance;
mod bridge;
mod code_intel_dom;
mod components;
mod devtools;
mod dispatch;
mod highlight_worker;
mod image_source;
mod line_source;
mod markdown;
mod notices;
mod perf;
mod send;
mod sidebar_layout;
mod state;
mod syntax_highlight;
mod term_bridge;
mod voice;

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_test_support {
    use leptos::prelude::*;
    use std::{any::Any, ops::Deref};

    pub fn mount_to<F, N>(
        parent: web_sys::HtmlElement,
        view: F,
    ) -> leptos::mount::UnmountHandle<N::State>
    where
        F: FnOnce() -> N + 'static,
        N: IntoView,
    {
        static INITIALIZE: std::sync::Once = std::sync::Once::new();
        INITIALIZE.call_once(|| {
            crate::perf::install_task_diagnostics()
                .expect("Install the UI executor before test mounts");
        });
        leptos::mount::mount_to(parent, view)
    }

    pub struct ScopedRoot(web_sys::HtmlElement);

    impl ScopedRoot {
        pub fn new(root: web_sys::HtmlElement, owner: &str) -> Self {
            root.set_attribute("data-test-fixture", owner).unwrap();
            Self(root)
        }
    }

    impl Deref for ScopedRoot {
        type Target = web_sys::HtmlElement;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for ScopedRoot {
        fn drop(&mut self) {
            self.0.remove();
        }
    }

    pub struct Mounted<T> {
        value: T,
        _handle: Box<dyn Any>,
    }

    impl<T> Mounted<T> {
        pub fn new(handle: impl Any, value: T) -> Self {
            Self {
                value,
                _handle: Box::new(handle),
            }
        }
    }

    impl<T> Deref for Mounted<T> {
        type Target = T;

        fn deref(&self) -> &Self::Target {
            &self.value
        }
    }
}

use leptos::prelude::*;

fn main() {
    console_error_panic_hook::set_once();

    // The same wasm bundle runs in two contexts: the main page (with a
    // `window`) and the syntax-highlighting Web Worker (`window` is
    // absent there — only `self` exists). Branch on that instead of
    // using two separate wasm targets, which would double the bundle
    // download.
    if web_sys::window().is_none() {
        // Logging in the worker goes to its own console output; the
        // browser dev-tools merge it into the main thread's console
        // by default.
        let _ = console_log::init_with_level(log::Level::Info);
        highlight_worker::worker_main();
        return;
    }

    console_log::init_with_level(log::Level::Debug).expect("failed to init logger");
    perf::install_local_diagnostics();
    perf::install_diagnostics();
    perf::install_task_diagnostics().expect("Install the UI executor before mounting");
    perf::startup_phase(perf::FrontendStartupPhase::MountBegin);
    mount_to_body(app::App);
    perf::startup_phase(perf::FrontendStartupPhase::MountReturned);
}
