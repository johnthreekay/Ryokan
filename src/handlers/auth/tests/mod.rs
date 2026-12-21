//! Auth handler tests, one file per area. Throttle tests use a unique key
//! per test, since `LOGIN_FAILURES` is process-wide and tests run in
//! parallel.

mod csrf;
mod forgot_password;
mod proxy_headers;
mod sanitize;
mod sessions;
mod setup;
mod throttle;
mod timing_equalization;
