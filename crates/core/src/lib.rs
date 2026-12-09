//! Ferrocast's pure core: events, dedupe, templates, alert rules and queue, commands, filters.
//!
//! Nothing here does I/O, reads a clock or spawns tasks. Callers pass time in as
//! [`event::Millis`], which keeps every rule a plain function that is cheap to test with
//! hostile input and could run in the browser editor later.

mod html_entities;
mod macros;

pub mod alert;
pub mod api_keys;
pub mod auto_quality;
pub mod autoreply;
pub mod chatbot;
pub mod cloudbot;
pub mod command;
pub mod credits;
pub mod dedupe;
pub mod design;
pub mod diagnostics;
pub mod discord;
pub mod event;
pub mod filter;
pub mod giveaway;
pub mod goal;
pub mod health;
pub mod labels;
pub mod layer;
pub mod links;
pub mod loyalty;
pub mod moderation;
pub mod moments;
pub mod money;
pub mod overlay;
pub mod poll;
pub mod queue;
pub mod recap;
pub mod sample;
pub mod show;
pub mod starter;
pub mod stream_info;
pub mod template;
pub mod totals;
pub mod tts;
pub mod welcome;
