//! JOONS 3.0 - JOONS Exec 261219
//!
//! Command execution module. The local shell (PowerShell or cmd on
//! Windows, bash or sh on Linux) does the work; this module only
//! starts it with explicit arguments and returns bounded stdout
//! and stderr with the exit code. No command rewriting, filtering,
//! ranking or judging. Remote routing (`target_pc`) is injected
//! by the gateway; this module always executes locally.

pub mod mcp;
pub mod tools;

pub const PRODUCT: &str = "JOONS 3.0";
pub const MODULE: &str = "JOONS Exec 261219";
pub const REVISION: &str = "261219";
pub const SCHEMA_VERSION: u32 = 1;
pub const BUILD_COMMIT: &str = env!("JOONS_BUILD_COMMIT");
