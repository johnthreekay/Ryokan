//! `GET /themes/{file}`: a theme of the person's own, out of the data
//! folder's `themes/` (`services::theme`). The themes that ship are
//! static files under `/static/css/themes/`.
//!
//! In the public routes, with no session: the sign-in page is drawn in
//! the theme too. What it serves is a stylesheet the owner put on the
//! disk, and nothing else in that folder: the name has to be a theme
//! id plus `.css`, and the path is built from the id.
//!
//! `Cache-Control: no-cache`, so the file is asked for again with every
//! page and an edit shows on the next reload, which is what makes a
//! theme something to tinker with. It is a few kilobytes.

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
