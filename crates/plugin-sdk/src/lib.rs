//! Rust bindings for the `pagermaid:plugin@1.0.0` component world.
//! Implement [`Plugin`] and invoke [`export_plugin!`] once in a cdylib.

#[doc(hidden)]
pub mod bindings {
    wit_bindgen::generate!({
        path: "wit",
        world: "plugin",
        pub_export_macro: true,
    });
}

pub use bindings::pagermaid::plugin::{
    host,
    types::{Action, Event, Identity, Trigger},
};

pub trait Plugin {
    const ID: &'static str;
    const VERSION: &'static str;

    /// Host operations are committed together after a successful callback.
    fn dispatch(event: Event, reason: Trigger) -> Result<(), String>;
}

#[doc(hidden)]
pub struct Adapter<P>(core::marker::PhantomData<P>);

impl<P: Plugin> bindings::Guest for Adapter<P> {
    fn identify() -> Identity {
        Identity {
            id: P::ID.into(),
            version: P::VERSION.into(),
        }
    }

    fn dispatch(update: Event, reason: Trigger) -> Result<(), String> {
        P::dispatch(update, reason)
    }
}

#[macro_export]
macro_rules! export_plugin {
    ($plugin:ty) => {
        #[cfg(target_arch = "wasm32")]
        const _: () = {
            type PagerMaidComponent = $crate::Adapter<$plugin>;
    $crate::bindings::export!(PagerMaidComponent with_types_in $crate::bindings);
        };
    };
}
