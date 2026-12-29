use crate::{config::VERSION, subscriptions::applet};
use cosmic_notifications_util::{ActionId, CloseReason, Notification};
use std::{collections::HashMap, num::NonZeroU32};
use tokio::sync::{
    Mutex,
    mpsc::{Receiver, Sender, UnboundedReceiver, UnboundedSender, channel, unbounded_channel},
};
use tracing::error;

use zbus::{
    Connection, connection::Builder as ConnectionBuilder, interface, object_server::SignalEmitter,
};

use super::applet::NotificationsApplet;

const PATH: &str = "/org/freedesktop/Notifications";

/// What the D-Bus servers received.
#[derive(Debug)]
pub enum Input {
    Notification(Notification),
    Replace(Notification),
    CloseNotification(u32),
    AppletActivated { id: u32, action: ActionId },
    AppletConn(Connection),
}

/// What the UI has to act on.
#[derive(Debug, Clone)]
pub enum Event {
    Notification(Notification),
    Replace(Notification),
    CloseNotification(u32),
    AppletActivated { id: u32, action: ActionId },
}

/// Signals the UI asks to have sent. They go out in the order given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    Activated {
        token: Option<String>,
        id: u32,
        action: String,
    },
    Closed(u32, CloseReason),
}

/// Starts the notification server, and the socket for the panel applet, on the
/// current tokio runtime.
pub fn start() -> (Receiver<Event>, UnboundedSender<Signal>) {
    let (events, event_rx) = channel(100);
    let (signals, signal_rx) = unbounded_channel();
    tokio::spawn(async move {
        if let Err(err) = serve(events, signal_rx).await {
            error!("The notification server stopped: {err}");
        }
    });
    (event_rx, signals)
}

async fn serve(events: Sender<Event>, mut signals: UnboundedReceiver<Signal>) -> zbus::Result<()> {
    let (tx, mut rx) = channel(100);
    let _panel = match applet::setup_panel_conn(tx.clone()).await {
        Ok(conn) => Some(conn),
        Err(err) => {
            error!("Failed to setup panel dbus server {err}");
            None
        }
    };
    let conn = connect(tx).await?;
    let server = conn
        .object_server()
        .interface::<_, Notifications>(PATH)
        .await?;

    loop {
        tokio::select! {
            input = rx.recv() => {
                let event = match input {
                    Some(Input::Notification(n)) => Event::Notification(n),
                    Some(Input::Replace(n)) => Event::Replace(n),
                    Some(Input::CloseNotification(id)) => Event::CloseNotification(id),
                    Some(Input::AppletActivated { id, action }) => {
                        Event::AppletActivated { id, action }
                    }
                    Some(Input::AppletConn(c)) => {
                        server.get().await.2.lock().await.push(c);
                        continue;
                    }
                    None => return Ok(()),
                };
                if events.send(event).await.is_err() {
                    return Ok(());
                }
            }
            signal = signals.recv() => {
                let emitter = server.signal_emitter();
                let sent = match signal {
                    Some(Signal::Activated { token, id, action }) => {
                        if let Some(token) = token
                            && let Err(err) =
                                Notifications::activation_token(emitter, id, &token).await
                        {
                            error!("Failed to signal notification with token {err}");
                        }
                        Notifications::action_invoked(emitter, id, &action).await
                    }
                    Some(Signal::Closed(id, reason)) => {
                        Notifications::notification_closed(emitter, id, reason as u32).await
                    }
                    None => return Ok(()),
                };
                if let Err(err) = sent {
                    error!("Failed to signal the sender of a notification {err}");
                }
            }
        }
    }
}

/// Takes the notification server's name, waiting a moment for it to be freed.
async fn connect(tx: Sender<Input>) -> zbus::Result<Connection> {
    for _ in 0..5 {
        let server = Notifications(
            tx.clone(),
            Mutex::new(NonZeroU32::MIN),
            Mutex::new(Vec::new()),
        );
        match ConnectionBuilder::session()
            .name("org.freedesktop.Notifications")
            .serve_at(PATH, server)
            .build()
            .await
        {
            Ok(conn) => return Ok(conn),
            Err(err) => {
                error!("Failed to create connection at {PATH}: {err}");
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            }
        }
    }

    Err(zbus::Error::Failure(
        "Failed to create the dbus server".to_string(),
    ))
}

pub struct Notifications(Sender<Input>, Mutex<NonZeroU32>, Mutex<Vec<Connection>>);

#[interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    async fn close_notification(&self, id: u32) {
        if let Err(err) = self.0.send(Input::CloseNotification(id)).await {
            tracing::error!("Failed to send close notification: {}", err);
        }
    }

    /// "action-icons"	Supports using icons instead of text for displaying actions. Using icons for actions must be enabled on a per-notification basis using the "action-icons" hint.
    /// "actions"	The server will provide the specified actions to the user. Even if this cap is missing, actions may still be specified by the client, however the server is free to ignore them.
    /// "body"	Supports body text. Some implementations may only show the summary (for instance, onscreen displays, marquee/scrollers)
    /// "body-hyperlinks"	The server supports hyperlinks in the notifications.
    /// "body-images"	The server supports images in the notifications.
    /// "body-markup"	Supports markup in the body text. If marked up text is sent to a server that does not give this cap, the markup will show through as regular text so must be stripped clientside.
    /// "icon-multi"	The server will render an animation of all the frames in a given image array. The client may still specify multiple frames even if this cap and/or "icon-static" is missing, however the server is free to ignore them and use only the primary frame.
    /// "icon-static"	Supports display of exactly 1 frame of any given image array. This value is mutually exclusive with "icon-multi", it is a protocol error for the server to specify both.
    /// "persistence"	The server supports persistence of notifications. Notifications will be retained until they are acknowledged or removed by the user or recalled by the sender. The presence of this capability allows clients to depend on the server to ensure a notification is seen and eliminate the need for the client to display a reminding function (such as a status icon) of its own.
    /// "sound"	The server supports sounds on notifications. If returned, the server must support the "sound-file" and "suppress-sound" hints.
    async fn get_capabilities(&self) -> Vec<&'static str> {
        vec![
            "body",
            "icon-static",
            "persistence",
            "actions",
            // TODO support these
            "action-icons",
            "body-markup",
            "body-hyperlinks",
            "sound",
        ]
    }

    #[zbus(out_args("name", "vendor", "version", "spec_version"))]
    async fn get_server_information(
        &self,
    ) -> (&'static str, &'static str, &'static str, &'static str) {
        ("cosmic-notifications", "System76", VERSION, "1.2")
    }

    ///
    /// app_name	STRING	The optional name of the application sending the notification. Can be blank.
    ///
    /// replaces_id	UINT32	The optional notification ID that this notification replaces. The server must atomically (ie with no flicker or other visual cues) replace the given notification with this one. This allows clients to effectively modify the notification while it's active. A value of value of 0 means that this notification won't replace any existing notifications.
    ///
    /// app_icon	STRING	The optional program icon of the calling application. See Icons and Images. Can be an empty string, indicating no icon.
    ///
    /// summary	STRING	The summary text briefly describing the notification.
    ///
    /// body	STRING	The optional detailed body text. Can be empty.
    ///
    /// actions	as	Actions are sent over as a list of pairs. Each even element in the list (starting at index 0) represents the identifier for the action. Each odd element in the list is the localized string that will be displayed to the user.
    ///
    /// hints	a{sv}	Optional hints that can be passed to the server from the client program. Although clients and servers should never assume each other supports any specific hints, they can be used to pass along information, such as the process PID or window ID, that the server may be able to make use of. See Hints. Can be empty.
    /// expire_timeout	INT32
    ///
    /// The timeout time in milliseconds since the display of the notification at which the notification should automatically close.
    /// If -1, the notification's expiration time is dependent on the notification server's settings, and may vary for the type of notification. If 0, never expire.
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<&str>,
        hints: HashMap<&str, zbus::Variant<'_>>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id == 0 {
            let mut next_id = self.1.lock().await;
            let id = *next_id;
            *next_id = match id.checked_add(1) {
                Some(id) => id,
                None => {
                    tracing::warn!("Notification ID overflowed");
                    NonZeroU32::new(1).unwrap()
                }
            };
            id.get()
        } else {
            replaces_id
        };
        let hints_clone = hints
            .iter()
            .filter_map(|(k, v)| Some((*k, v.try_clone().ok()?)))
            .collect();
        let n = Notification::new(
            app_name,
            id,
            app_icon,
            summary,
            body,
            actions.clone(),
            hints_clone,
            expire_timeout,
        );

        if !n.transient() {
            let mut applets = self.2.lock().await;
            let mut new_conns = Vec::with_capacity(applets.len());
            for c in applets.drain(..) {
                let object_server = c.object_server();
                let Ok(Ok(iface_ref)) = tokio::time::timeout(
                    tokio::time::Duration::from_millis(100),
                    object_server
                        .interface::<_, NotificationsApplet>("/com/system76/NotificationsApplet"),
                )
                .await
                else {
                    continue;
                };
                let hints_clone = hints
                    .iter()
                    .filter_map(|(k, v)| Some((*k, v.try_clone().ok()?)))
                    .collect();
                match tokio::time::timeout(
                    tokio::time::Duration::from_millis(500),
                    NotificationsApplet::notify(
                        iface_ref.signal_emitter(),
                        app_name,
                        id,
                        app_icon,
                        summary,
                        body,
                        actions.clone(),
                        hints_clone,
                        expire_timeout,
                    ),
                )
                .await
                {
                    Ok(Err(err)) => error!("Failed to notify applet of notification {}", err),
                    Err(err) => error!("Failed to notify applet of notification {}", err),
                    Ok(_) => {}
                }
                new_conns.push(c);
            }
            *applets = new_conns;
        }

        if let Err(err) = self
            .0
            .send(if replaces_id == 0 {
                Input::Notification(n)
            } else {
                Input::Replace(n)
            })
            .await
        {
            tracing::error!("Failed to send notification: {}", err);
        }

        id
    }

    #[zbus(signal)]
    async fn action_invoked(
        signal_ctxt: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn activation_token(
        signal_ctxt: &SignalEmitter<'_>,
        id: u32,
        activation_token: &str,
    ) -> zbus::Result<()>;

    /// id	UINT32	The ID of the notification that was closed.
    /// reason	UINT32
    ///
    /// The reason the notification was closed.
    ///
    /// 1 - The notification expired.
    ///
    /// 2 - The notification was dismissed by the user.
    ///
    /// 3 - The notification was closed by a call to CloseNotification.
    ///
    /// 4 - Undefined/reserved reasons.
    #[zbus(signal)]
    async fn notification_closed(
        signal_ctxt: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}
