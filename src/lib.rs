//! cryocon-gui — a small GUI for the Cryo-con Model 22C controller.
//!
//! Module map:
//! - [`device`]     protocol + background worker thread (TCP :5000)
//! - [`schedule`]   schedule grammar, parser, runner thread
//! - [`rate_calib`] live measurement of this unit's ramp-rate scaling
//! - [`ramp`]       the *planned* temperature of the ramp under way
//! - [`logging`]    CSV log writer (bash-toolchain compatible)
//! - [`platform`]   keeping the app out of macOS App Nap while connected
//! - [`ui`]         the eframe/egui application

pub mod device;
pub mod logging;
pub mod platform;
pub mod ramp;
pub mod rate_calib;
pub mod schedule;
pub mod ui;
