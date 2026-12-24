#![forbid(unsafe_code)]

pub mod config;
pub mod db;
pub mod logging;
pub mod providers;
pub mod secrets;
pub mod sync;
pub mod crud;
pub mod detail;
pub mod manage;
pub mod budgets;
pub mod alerts;
pub mod subscriptions;

pub use zeroize::Zeroizing;
