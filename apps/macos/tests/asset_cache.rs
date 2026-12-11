#[gpui::test]
fn eviction_removes_cached_data_without_starting_a_load(cx: &gpui::TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static LOADS: AtomicUsize = AtomicUsize::new(0);
    struct Cached;
    impl gpui::Asset for Cached {
        type Source = u8;
        type Output = u8;
        fn load(
            source: u8,
            _: &mut gpui::App,
        ) -> impl std::future::Future<Output = u8> + Send + 'static {
            LOADS.fetch_add(1, Ordering::Relaxed);
            let value = source;
            async move {
                if value == 0 {
                    std::future::pending().await
                } else {
                    value
                }
            }
        }
    }
    let initial = LOADS.load(Ordering::Relaxed);
    cx.update(|cx| {
        cx.remove_asset::<Cached>(&1);
        assert_eq!(LOADS.load(Ordering::Relaxed), initial);
        assert_eq!(cx.fetch_asset::<Cached>(&1), None);
        assert_eq!(cx.fetch_asset::<Cached>(&0), None);
    });
    cx.run_until_parked();
    cx.update(|cx| {
        assert_eq!(cx.fetch_asset::<Cached>(&1), Some(1));
        cx.remove_asset::<Cached>(&1);
        assert!(cx.has_asset::<Cached>(&0));
        cx.remove_asset::<Cached>(&0);
        assert!(!cx.has_asset::<Cached>(&0), "pending entry must be removed");
        assert!(!cx.has_asset::<Cached>(&1), "loaded entry must be removed");
        cx.remove_asset::<Cached>(&1);
        assert_eq!(LOADS.load(Ordering::Relaxed), initial + 2);
    });
}

#[gpui::test]
fn discarding_a_thumbnail_releases_its_inactive_atlas_tile(cx: &mut gpui::TestAppContext) {
    use gpui::{
        Context, ImgResourceLoader, IntoElement, ParentElement as _, Render, Resource, Styled as _,
        Window, div, img, px,
    };
    use std::{path::Path, sync::Arc};

    struct Thumbnail(Option<Arc<Path>>);
    impl Render for Thumbnail {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().children(
                self.0
                    .iter()
                    .map(|path| img(Arc::clone(path)).size(px(16.))),
            )
        }
    }

    let path: Arc<Path> = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("platform/resources/dmg-background.png")
        .into();
    let resource = Resource::Path(Arc::clone(&path));
    let (view, cx) = cx.add_window_view(|_, _| Thumbnail(Some(path)));
    cx.run_until_parked();
    let id = cx.update(|window, cx| {
        window.draw(cx).clear(cx);
        let image = cx
            .fetch_asset::<ImgResourceLoader>(&resource)
            .expect("thumbnail loaded")
            .expect("thumbnail decoded");
        assert!(window.has_image_atlas_entry(&image));
        image.id
    });
    view.update(cx, |view, cx| {
        view.0 = None;
        cx.remove_asset::<ImgResourceLoader>(&resource);
        cx.notify();
    });
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert!(!window.has_image_frame_atlas_entry(id, 0));
    });
}
