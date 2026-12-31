//! Keyed transformable reader/writer locks, in memory and over lock files
//! (`flock`). A waiting acquire can be cancelled. The engine locks the result of
//! each addr with them.

pub mod hlock;
