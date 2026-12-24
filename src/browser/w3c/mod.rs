//! The W3C WebDriver protocol, spoken directly over HTTP. chromedriver and
//! geckodriver share all of it.

mod driver;
mod elements;
mod session;
mod turnstile;

pub use driver::{Driver, DriverSpec};
pub use session::{Session, free_local_port};
pub use turnstile::{CHALLENGE_FRAME, Checkbox};
