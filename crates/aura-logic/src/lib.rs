//! Aura logic engine: TypeLua → Lua compilation, the sandboxed Lua 5.4 page
//! VM, browser script APIs, execution budgets and validation of the
//! declarative AuraUI widget tree.
//!
//! This crate is independent of the browser product and of the renderer: it
//! produces a validated [`aura_aui::widget::WidgetNode`] tree and a queue of
//! [`HostAction`] side effects for whatever host embeds it.
//!
//! SPDX-License-Identifier: MIT

pub mod compile;
pub mod host;
pub mod vm;

pub use aura_aui::widget::{CallbackArg, CallbackRef};
pub use compile::{compile_document, CompiledPage, PageDiag, MAX_DOCUMENT_BYTES};
pub use host::{
    FetchAction, FetchOutcome, HostAction, InternalAction, InternalBookmark, InternalData,
    InternalHistory, InternalSpace, InternalTab,
};
pub use vm::{PageConfig, PageRuntime, RenderedPage};
