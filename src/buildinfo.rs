/// The version reported by `GET /` and by every `/v1` response. `build.rs`
/// stamps it from `VERSION` or `git describe`; the fallback is the package
/// version.
pub const VERSION: &str = env!("FLARESOLVERR_VERSION");
