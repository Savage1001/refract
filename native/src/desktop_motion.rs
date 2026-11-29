use gpui::App;

#[cfg(target_os = "macos")]
pub(super) fn watch(cx: &mut App) {
    use block2::RcBlock;
    use objc2_app_kit::{NSWorkspace, NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification};

    let workspace = NSWorkspace::sharedWorkspace();
    let center = workspace.notificationCenter();
    let (notify, changes) = async_channel::bounded::<()>(1);
    // AppKit can deliver workspace notifications off the UI thread. The callback
    // only wakes the GPUI task, which reads the preference on the foreground.
    let callback = RcBlock::new(move |_| {
        let _ = notify.try_send(());
    });
    let observer = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification),
            None,
            None,
            &callback,
        )
    };
    cx.on_app_quit(move |_| {
        unsafe { center.removeObserver((*observer).as_ref()) };
        std::future::ready(())
    })
    .detach();

    cx.set_reduce_motion(workspace.accessibilityDisplayShouldReduceMotion());
    cx.spawn(async move |cx| {
        while changes.recv().await.is_ok() {
            cx.update(|cx| {
                cx.set_reduce_motion(workspace.accessibilityDisplayShouldReduceMotion())
            });
        }
    })
    .detach();
}

#[cfg(target_os = "linux")]
pub(super) fn watch(cx: &mut App) {
    use ashpd::desktop::settings::{ReducedMotion, Settings};
    use futures_util::StreamExt;
    use std::pin::pin;

    const GNOME_INTERFACE: &str = "org.gnome.desktop.interface";
    const ENABLE_ANIMATIONS: &str = "enable-animations";

    cx.spawn(async move |cx| {
        let apply = |reduced| cx.update(|cx| cx.set_reduce_motion(reduced));
        let Ok(settings) = Settings::new().await else {
            return;
        };
        let changes = settings.receive_reduced_motion_changed().await;
        if let Ok(preference) = settings.reduced_motion().await {
            apply(preference == ReducedMotion::ReducedMotion);
            if let Ok(changes) = changes {
                let mut changes = pin!(changes);
                while let Some(preference) = changes.next().await {
                    apply(preference == ReducedMotion::ReducedMotion);
                }
            }
            return;
        }
        drop(changes);

        // Older GNOME settings portals may only expose the desktop-specific key.
        let changes = settings
            .receive_setting_changed_with_args::<bool>(GNOME_INTERFACE, ENABLE_ANIMATIONS)
            .await;
        if let Ok(enabled) = settings
            .read::<bool>(GNOME_INTERFACE, ENABLE_ANIMATIONS)
            .await
        {
            apply(!enabled);
        }
        if let Ok(changes) = changes {
            let mut changes = pin!(changes);
            while let Some(change) = changes.next().await {
                if let Ok(enabled) = change {
                    apply(!enabled);
                }
            }
        }
    })
    .detach();
}
