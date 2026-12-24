//! Share discovery and immutable font bytes between live renderers, not mutable shaping caches.
use cosmic_text::{FontSystem, fontdb::Database};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub(crate) struct FontCatalog {
    locale: String,
    db: Database,
}

fn acquire(
    cache: &Mutex<Weak<FontCatalog>>,
    load: impl FnOnce() -> FontSystem,
) -> (Arc<FontCatalog>, FontSystem) {
    let mut slot = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(catalog) = slot.upgrade() {
        drop(slot);
        let fonts = FontSystem::new_with_locale_and_db(catalog.locale.clone(), catalog.db.clone());
        return (catalog, fonts);
    }
    let fonts = load();
    let catalog = Arc::new(FontCatalog {
        locale: fonts.locale().to_owned(),
        db: fonts.db().clone(),
    });
    *slot = Arc::downgrade(&catalog);
    (catalog, fonts)
}

pub(crate) fn new_font_system() -> (Arc<FontCatalog>, FontSystem) {
    static CACHE: OnceLock<Mutex<Weak<FontCatalog>>> = OnceLock::new();
    acquire(CACHE.get_or_init(Mutex::default), || {
        let mut fonts = FontSystem::new();
        for face in crate::fonts::bundled_font_data() {
            fonts.db_mut().load_font_data(face.to_vec());
        }
        fonts
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic_text::fontdb::{Family, Query, Source, Style, Weight};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn empty(locale: &str) -> FontSystem {
        FontSystem::new_with_locale_and_db(locale.to_owned(), Database::new())
    }

    #[test]
    fn overlapping_owners_discover_once_and_last_drop_allows_reload() {
        let cache = Mutex::default();
        let loads = AtomicUsize::new(0);
        let load = || {
            loads.fetch_add(1, Ordering::SeqCst);
            empty("first")
        };
        let (a, fonts) = acquire(&cache, load);
        let weak = Arc::downgrade(&a);
        let (b, other) = acquire(&cache, || panic!("must reuse live catalog"));
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(fonts.locale(), other.locale());
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        drop(a);
        assert!(weak.upgrade().is_some());
        drop(b);
        assert!(weak.upgrade().is_none());
        let (_, reloaded) = acquire(&cache, || {
            loads.fetch_add(1, Ordering::SeqCst);
            empty("next")
        });
        assert_eq!(reloaded.locale(), "next");
        assert_eq!(loads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn concurrent_first_users_publish_one_complete_catalog() {
        let cache = Mutex::default();
        let ready = std::sync::Barrier::new(8);
        let loads = AtomicUsize::new(0);
        let users = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        ready.wait();
                        acquire(&cache, || {
                            loads.fetch_add(1, Ordering::SeqCst);
                            empty("concurrent")
                        })
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        for (catalog, fonts) in &users {
            assert!(Arc::ptr_eq(&users[0].0, catalog));
            assert_eq!(fonts.locale(), "concurrent");
        }
        let weak = Arc::downgrade(&users[0].0);
        drop(users);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn clones_share_four_face_bytes_but_keep_independent_databases() {
        let cache = Mutex::default();
        let (catalog, mut first) = acquire(&cache, || {
            let mut fonts = empty("en-US");
            for face in crate::fonts::bundled_font_data() {
                fonts.db_mut().load_font_data(face.to_vec());
            }
            fonts
        });
        let (_, second) = acquire(&cache, || panic!("must reuse"));
        assert_eq!(second.locale(), "en-US");
        assert_eq!(second.db().faces().count(), 4);
        for (weight, style) in [
            (Weight::NORMAL, Style::Normal),
            (Weight::BOLD, Style::Normal),
            (Weight::NORMAL, Style::Italic),
            (Weight::BOLD, Style::Italic),
        ] {
            let id = second
                .db()
                .query(&Query {
                    families: &[Family::Name(crate::fonts::BUNDLED_FONT_FAMILY)],
                    weight,
                    style,
                    ..Default::default()
                })
                .unwrap();
            let face = second.db().face(id).unwrap();
            assert_eq!((face.weight, face.style), (weight, style));
            let Source::Binary(a) = &face.source else {
                panic!("bundled bytes")
            };
            let Source::Binary(b) = &catalog.db.face(id).unwrap().source else {
                panic!("catalog bytes")
            };
            let Source::Binary(c) = &first.db().face(id).unwrap().source else {
                panic!("first bytes")
            };
            assert!(Arc::ptr_eq(a, b));
            assert!(Arc::ptr_eq(a, c));
            first.db_mut().remove_face(id);
        }
        assert_eq!(first.db().faces().count(), 0);
        assert_eq!(second.db().faces().count(), 4);
        assert_eq!(catalog.db.faces().count(), 4);
    }

    #[test]
    fn interrupted_initialization_can_retry_without_a_partial_catalog() {
        let cache = Mutex::default();
        assert!(std::panic::catch_unwind(|| acquire(&cache, || panic!("load failed"))).is_err());
        let (catalog, fonts) = acquire(&cache, || empty("retry"));
        assert_eq!(fonts.locale(), "retry");
        assert_eq!(catalog.locale, "retry");
    }
}
