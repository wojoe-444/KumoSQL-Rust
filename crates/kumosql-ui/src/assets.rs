//! The frontend, embedded in the binary: every page, stylesheet, script, image and the vendored
//! Cytoscape.js. Nothing is read from disk or fetched from the internet at run time.
//!
//! HTML pages carry the placeholder [`TOKEN_PLACEHOLDER`] in their
//! `<meta name="kumosql-session-token">` element; [`page_with_token`] replaces it with the
//! per-process session secret before a page is served, so `session.js` can add the
//! `X-KumoSQL-Session` header to the page's own API calls.

/// The text the HTML pages hold where the session token goes.
pub const TOKEN_PLACEHOLDER: &str = "__KUMOSQL_SESSION_TOKEN__";

pub const HTML: &str = "text/html; charset=utf-8";
pub const JS: &str = "text/javascript; charset=utf-8";
pub const CSS: &str = "text/css; charset=utf-8";
pub const SVG: &str = "image/svg+xml";
pub const JPEG: &str = "image/jpeg";

/// One embedded file.
#[derive(Debug, Clone, Copy)]
pub struct Asset {
    /// The file name under `static/`.
    pub file: &'static str,
    pub content_type: &'static str,
    pub body: &'static [u8],
}

impl Asset {
    pub fn is_html(&self) -> bool {
        self.content_type.starts_with("text/html")
    }
}

macro_rules! asset {
    ($file:literal, $kind:expr) => {
        Asset {
            file: $file,
            content_type: $kind,
            body: include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/static/", $file)),
        }
    };
}

const INDEX: Asset = asset!("index.html", HTML);
const BROWSE: Asset = asset!("browse.html", HTML);
const REFACTOR: Asset = asset!("refactor.html", HTML);
const SHARED_MODELS: Asset = asset!("shared-models.html", HTML);
const REDUCE: Asset = asset!("reduce.html", HTML);
const INSIGHTS: Asset = asset!("insights.html", HTML);

/// Every route that serves a file, and the file (several routes share a page).
pub const ROUTES: &[(&str, Asset)] = &[
    ("/", INDEX),
    ("/browse", BROWSE),
    ("/browse/", BROWSE),
    ("/refactor", REFACTOR),
    ("/shared-models", SHARED_MODELS),
    ("/reduce", REDUCE),
    ("/graph", INSIGHTS),
    ("/cost", INSIGHTS),
    ("/changes", INSIGHTS),
    ("/favicon.svg", asset!("favicon.svg", SVG)),
    ("/assets/shared-models.js", asset!("shared-models.js", JS)),
    (
        "/assets/shared-models.css",
        asset!("shared-models.css", CSS),
    ),
    ("/assets/reduce.js", asset!("reduce.js", JS)),
    ("/assets/reduce.css", asset!("reduce.css", CSS)),
    ("/assets/patch-view.js", asset!("patch-view.js", JS)),
    ("/assets/refactor.js", asset!("refactor.js", JS)),
    ("/assets/refactor.css", asset!("refactor.css", CSS)),
    ("/assets/settings.js", asset!("settings.js", JS)),
    ("/assets/scopes.js", asset!("scopes.js", JS)),
    ("/assets/tags.js", asset!("tags.js", JS)),
    ("/assets/catalogs.js", asset!("catalogs.js", JS)),
    ("/assets/datasources.js", asset!("datasources.js", JS)),
    ("/assets/style.css", asset!("style.css", CSS)),
    ("/assets/shell.css", asset!("shell.css", CSS)),
    ("/assets/shell.js", asset!("shell.js", JS)),
    ("/assets/session.js", asset!("session.js", JS)),
    ("/assets/app.js", asset!("app.js", JS)),
    ("/assets/evidence.js", asset!("evidence.js", JS)),
    ("/assets/insights.css", asset!("insights.css", CSS)),
    (
        "/assets/vendor/cytoscape.min.js",
        asset!("vendor/cytoscape.min.js", JS),
    ),
    ("/assets/lineage-view.js", asset!("lineage-view.js", JS)),
    ("/assets/insights.js", asset!("insights.js", JS)),
    ("/assets/browse.css", asset!("browse.css", CSS)),
    ("/assets/bqprojects.js", asset!("bqprojects.js", JS)),
    ("/assets/browse.js", asset!("browse.js", JS)),
    ("/assets/background.jpg", asset!("background.jpg", JPEG)),
];

/// The embedded file a route serves.
pub fn lookup(route: &str) -> Option<&'static Asset> {
    ROUTES
        .iter()
        .find(|(path, _)| *path == route)
        .map(|(_, asset)| asset)
}

/// Routes that serve an HTML page.
pub fn page_routes() -> impl Iterator<Item = &'static str> {
    ROUTES
        .iter()
        .filter(|(_, asset)| asset.is_html())
        .map(|(path, _)| *path)
}

/// The body to serve: HTML pages get the session token in place of the placeholder.
pub fn page_with_token(asset: &Asset, token: &str) -> Vec<u8> {
    if !asset.is_html() {
        return asset.body.to_vec();
    }
    let text = String::from_utf8_lossy(asset.body);
    text.replace(TOKEN_PLACEHOLDER, token).into_bytes()
}

/// The `Cytoscape.js` license shipped with the vendored copy.
pub const CYTOSCAPE_LICENSE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/static/vendor/cytoscape.LICENSE"
));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_holds_the_token_placeholder_before_its_scripts() {
        for route in page_routes() {
            let asset = lookup(route).unwrap();
            let text = std::str::from_utf8(asset.body).unwrap();
            let meta = text.find("kumosql-session-token").unwrap();
            let session = text.find("/assets/session.js").unwrap();
            let shell = text.find("/assets/shell.js").unwrap();
            assert!(meta < session && session < shell, "{route}");
            assert!(text.contains(TOKEN_PLACEHOLDER), "{route}");
        }
    }

    #[test]
    fn tokens_replace_the_placeholder_in_pages_only() {
        let page = page_with_token(lookup("/").unwrap(), "secret");
        let text = String::from_utf8(page).unwrap();
        assert!(text.contains(r#"name="kumosql-session-token" content="secret""#));
        assert!(!text.contains(TOKEN_PLACEHOLDER));
        let script = page_with_token(lookup("/assets/session.js").unwrap(), "secret");
        assert_eq!(script, lookup("/assets/session.js").unwrap().body);
    }

    #[test]
    fn the_vendored_graph_library_and_its_license_are_embedded() {
        let cytoscape = lookup("/assets/vendor/cytoscape.min.js").unwrap();
        assert!(cytoscape.body.len() > 100_000);
        assert!(CYTOSCAPE_LICENSE.contains("MIT") || CYTOSCAPE_LICENSE.contains("Permission"));
    }
}
