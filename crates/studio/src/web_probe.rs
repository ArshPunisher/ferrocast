//! A web page as the Studio draws it (the Browser source's own page), opened apart from a
//! collection so a test can look at its pictures: `tests/web_minimised.rs` asks whether an
//! overlay's animation goes on while the app's window is minimised.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use ferrocore::engine::Feed;

use crate::ffi::web::FedPage;

/// A page open as a source, and the feed its pictures arrive in.
#[derive(Debug)]
pub struct WebProbe {
    _page: FedPage,
    feed: Feed,
}

impl WebProbe {
    /// Opens `url` at `w`×`h`, picture 30 times a second. Only on the main thread (None
    /// elsewhere), as the page itself.
    pub fn open(url: &str, w: u32, h: u32) -> Option<Self> {
        let feed = Feed::default();
        let page = FedPage::open(url, w, h, "", 30, false, feed.clone())?;
        Some(Self { _page: page, feed })
    }

    /// A fingerprint of the newest picture that came since the last call, if one did.
    pub fn next_picture_hash(&self) -> Option<u64> {
        let p = self.feed.take_picture()?;
        let mut h = DefaultHasher::new();
        p.rgba.hash(&mut h);
        Some(h.finish())
    }
}
