//! Haul's download engine.
//!
//! * `http`  — segmented, resumable file downloads
//! * `hls`   — HLS stream downloads
//! * `grab`  — finding links in text and web pages
//! * `sites` — hosting sites: account sign-in and turning a file page into its file
//! * `engine` — the queue, scheduler, persistence and public API
//!
//! The engine makes no network request the user did not ask for: no telemetry, no update
//! checks, nothing in the background.

mod checksum;
mod engine;
mod grab;
pub mod hls;
mod http;
mod limiter;
mod model;
pub mod names;
mod net;
mod sites;
mod store;
#[doc(hidden)]
pub mod testutil;

pub use checksum::{hash_file, Algo};
pub use engine::{parse_checksum, AddRequest, Engine, EngineConfig, Event, Position};
pub use grab::{links_in_html, urls_from_input, urls_in_text, GrabResult, GrabbedLink, LinkInfo, PageResult};
pub use model::*;
