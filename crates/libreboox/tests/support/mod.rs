//! Shared test support. A test file uses it with `mod support;`.
//!
//! - `fake_ai`: an in-process OpenAI-compatible upstream (`FakeAi`) driven by `Script`s.
//! - `logs`: captures the `tracing` output of the current test thread (`logs::capture`).
//! - `harness`: the finished app with a signed-in tablet for the BOOX AI routes (`AiHarness`).
//! - `owner`: the finished app signed in as the owner, for the owner pages (`Owner`).

// Each test binary uses only part of this module.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

pub mod fake_ai;
pub mod harness;
pub mod logs;
pub mod owner;
