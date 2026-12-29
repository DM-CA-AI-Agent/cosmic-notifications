mod config;
mod placement;
mod state;
mod subscriptions;
mod view;

use config::APP_ID;
use cosmic_config::{Config, CosmicConfigEntry};
use cosmic_gpui::CosmicTheme;
use cosmic_notifications_config::NotificationsConfig;
use cosmic_panel_config::CosmicPanelConfig;
use futures::{StreamExt, channel::mpsc};
use gpui::{AppContext, QuitMode};
use tracing::{info, metadata::LevelFilter};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use crate::config::VERSION;

fn main() -> anyhow::Result<()> {
    color_backtrace::install();
    let trace = tracing_subscriber::registry();

    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::WARN.into())
        .from_env_lossy();
    #[cfg(feature = "systemd")]
    if let Ok(journald) = tracing_journald::layer() {
        trace
            .with(journald)
            .with(fmt::layer())
            .with(env_filter)
            .try_init()?;
    } else {
        trace.with(fmt::layer()).with(env_filter).try_init()?;
        tracing::warn!("Failed to connect to journald")
    }

    #[cfg(not(feature = "systemd"))]
    trace.with(fmt::layer()).with(env_filter).try_init()?;

    info!("cosmic-notifications ({})", APP_ID);
    info!("Version: {} ({})", VERSION, config::profile());

    // D-Bus runs on tokio; the UI runs on GPUI.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let _guard = runtime.enter();
    let (mut events, signals) = subscriptions::notifications::start();

    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            CosmicTheme::init(cx);
            CosmicTheme::follow_changes(cx);

            let config = load(
                cosmic_notifications_config::ID,
                NotificationsConfig::VERSION,
            );
            let daemon = cx.new(|_| view::Daemon::new(config, signals));
            follow(
                &daemon,
                cosmic_notifications_config::ID,
                view::Daemon::set_config,
                cx,
            );
            follow::<CosmicPanelConfig>(
                &daemon,
                "com.system76.CosmicPanel.Panel",
                view::Daemon::set_panel,
                cx,
            );
            follow::<CosmicPanelConfig>(
                &daemon,
                "com.system76.CosmicPanel.Dock",
                view::Daemon::set_dock,
                cx,
            );

            // This task keeps the daemon alive while nothing is on screen.
            cx.spawn(async move |cx| {
                while let Some(event) = events.recv().await {
                    daemon.update(cx, |daemon, cx| daemon.event(event, cx));
                }
                tracing::error!("No more notifications will arrive");
            })
            .detach();
        });
    Ok(())
}

/// Reads a setting, using defaults for whatever cannot be read.
fn load<T: CosmicConfigEntry + Default>(id: &str, version: u64) -> T {
    Config::new(id, version)
        .ok()
        .map(|config| {
            T::get_entry(&config).unwrap_or_else(|(errors, entry)| {
                for error in errors.into_iter().filter(cosmic_config::Error::is_err) {
                    tracing::error!(?error, id, "config load error");
                }
                entry
            })
        })
        .unwrap_or_default()
}

/// Hands the daemon a setting now and whenever it changes.
fn follow<T: CosmicConfigEntry + Default + 'static>(
    daemon: &gpui::Entity<view::Daemon>,
    id: &'static str,
    apply: fn(&mut view::Daemon, T, &mut gpui::Context<view::Daemon>),
    cx: &mut gpui::App,
) {
    daemon.update(cx, |daemon, cx| apply(daemon, load(id, T::VERSION), cx));
    let (changed, mut changes) = mpsc::unbounded();
    let watcher = Config::new(id, T::VERSION).and_then(|config| {
        config.watch(move |_, _| {
            changed.unbounded_send(()).ok();
        })
    });
    let watcher = match watcher {
        Ok(watcher) => watcher,
        Err(error) => {
            tracing::warn!(%error, id, "not following changes");
            return;
        }
    };
    let daemon = daemon.downgrade();
    cx.spawn(async move |cx| {
        // The files are watched for as long as the watcher lives.
        let _watcher = watcher;
        while changes.next().await.is_some() {
            if daemon
                .update(cx, |daemon, cx| apply(daemon, load(id, T::VERSION), cx))
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
}
