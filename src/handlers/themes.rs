//! `GET /themes/{file}`: a custom theme from the data folder's `themes/`
//! (`services::theme`). Shipped themes are static files under
//! `/static/css/themes/`.
//!
//! Public (no session), since the sign-in page is themed too. It serves
//! only a theme's stylesheet: the name must be a theme id plus `.css`, and
//! the path is built from the id.
//!
//! `Cache-Control: no-cache`, so an edit to the file shows on the next
//! reload.

use axum::{
    extract::Path,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::services::{paths, theme};

pub async fn custom_css(Path(file): Path<String>) -> Response {
    let Some(id) = file.strip_suffix(".css") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(css) = theme::custom_css_in(&paths::themes_dir(), id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The first paint of the next page is read off what is served now.
    theme::refresh_first_paint(id, &css);
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        css,
    )
        .into_response()
}
