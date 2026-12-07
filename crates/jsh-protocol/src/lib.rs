//! Command/Event schema 与事件总线，UI 与 Core 之间唯一通信契约。

pub mod bus;
pub mod schema;

pub use bus::EventBus;
pub use schema::{AiImageAttachment, Command, Event, Request};
