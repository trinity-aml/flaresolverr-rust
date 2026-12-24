//! Everything the backends share, and the backends themselves.

pub mod chromium;
pub mod client;
pub mod common;
pub mod country;
pub mod display;
pub mod drivers;
pub mod factory;
pub mod find;
pub mod geckodriver;
pub mod locale;
pub mod orphan;
pub mod proxy;
pub mod proxy_auth;
pub mod resolve;
pub mod rpc;
pub mod scripts;
pub mod targets;
pub mod transient;
pub mod types;
pub mod w3c;
pub mod widget;
pub mod xvfb;

pub use types::{
    BrowserConfig, Client, Cookie, DocumentResponse, Proxy, Request, Resolved, Solution, Widget,
};
