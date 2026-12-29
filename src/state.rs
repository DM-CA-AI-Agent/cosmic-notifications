//! Which notifications are waiting, shown and remembered. No UI here.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use cosmic_notifications_config::{NotificationsConfig, UrgencyFilter};
use cosmic_notifications_util::{ActionId, Notification};

const CRITICAL: u8 = 2;
/// How many expired notifications can still be activated from the applet.
const REMEMBERED: usize = 200;

/// The layer a notification is drawn on. `Overlay` is above fullscreen windows,
/// `Top` is hidden by them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stack {
    Overlay,
    Top,
}

#[derive(Default)]
pub struct State {
    cards: Vec<Notification>,
    hidden: VecDeque<Notification>,
    pub config: NotificationsConfig,
}

impl State {
    pub fn new(config: NotificationsConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// Adds a notification, and returns how long to show it. `None` means until
    /// it is dismissed.
    pub fn push(&mut self, notification: Notification) -> Option<Duration> {
        let timeout = self.timeout(&notification);
        match self.cards.iter_mut().find(|n| n.id == notification.id) {
            Some(card) => *card = notification,
            None => self.cards.push(notification),
        }
        timeout
    }

    /// Updates a notification in place. Its time on screen keeps running; one
    /// that is no longer shown is shown again.
    pub fn replace(&mut self, notification: Notification) -> Option<Option<Duration>> {
        if let Some(card) = self.cards.iter_mut().find(|n| n.id == notification.id) {
            *card = notification;
            return None;
        }
        self.hidden.retain(|n| n.id != notification.id);
        Some(self.push(notification))
    }

    fn timeout(&self, notification: &Notification) -> Option<Duration> {
        let limit = match notification.urgency() {
            CRITICAL => self.config.max_timeout_urgent,
            1 => self.config.max_timeout_normal,
            _ => self.config.max_timeout_low,
        };
        // A negative timeout leaves the choice to the server.
        let requested = u32::try_from(notification.expire_timeout).unwrap_or(3000);
        let millis = limit.map_or(requested, |limit| requested.min(limit));
        (millis > 0).then(|| Duration::from_millis(millis.into()))
    }

    /// Forgets a notification. Returns false if there was none with this id.
    pub fn close(&mut self, id: u32) -> bool {
        let before = self.cards.len() + self.hidden.len();
        self.cards.retain(|n| n.id != id);
        self.hidden.retain(|n| n.id != id);
        self.cards.len() + self.hidden.len() < before
    }

    /// Takes a notification off screen, keeping it for the applet.
    pub fn expire(&mut self, id: u32) {
        if let Some(position) = self.cards.iter().position(|n| n.id == id) {
            let notification = self.cards.remove(position);
            self.hidden.push_front(notification);
            self.hidden.truncate(REMEMBERED);
        }
    }

    pub fn set_config(&mut self, config: NotificationsConfig) {
        let silenced = config.do_not_disturb && !self.config.do_not_disturb;
        self.config = config;
        if silenced {
            let ids: Vec<u32> = self.cards.iter().map(|n| n.id).collect();
            for id in ids {
                self.expire(id);
            }
        }
    }

    pub fn stack_of(&self, notification: &Notification) -> Stack {
        match self.config.show_over_fullscreen {
            UrgencyFilter::All => Stack::Overlay,
            UrgencyFilter::UrgentOnly if notification.urgency() >= CRITICAL => Stack::Overlay,
            _ => Stack::Top,
        }
    }

    /// The notifications to draw on `stack`: the most urgent first, then the
    /// newest.
    pub fn visible(&self, stack: Stack) -> Vec<&Notification> {
        if self.config.do_not_disturb {
            return Vec::new();
        }
        let mut waiting: Vec<&Notification> = self
            .cards
            .iter()
            .filter(|n| self.stack_of(n) == stack)
            .collect();
        waiting.sort_by_key(|n| std::cmp::Reverse((n.urgency(), n.time)));

        // One app should not crowd out the others, but it may use slots that
        // nothing else wants.
        let slots = self.config.max_notifications as usize;
        let per_app = self.config.max_per_app as usize;
        let mut shown = HashMap::<&str, usize>::new();
        let mut chosen = vec![false; waiting.len()];
        let mut count = 0;
        for (index, notification) in waiting.iter().enumerate() {
            let of_app = shown.entry(&notification.app_name).or_default();
            let crowding = per_app > 0 && *of_app >= per_app && notification.urgency() < CRITICAL;
            if count < slots && !crowding {
                chosen[index] = true;
                *of_app += 1;
                count += 1;
            }
        }
        for slot in &mut chosen {
            if count < slots && !*slot {
                *slot = true;
                count += 1;
            }
        }

        waiting
            .into_iter()
            .zip(chosen)
            .filter_map(|(notification, chosen)| chosen.then_some(notification))
            .collect()
    }

    /// The action to invoke when a notification is activated: the one asked for
    /// if it has it, else its default, else its first.
    pub fn action(&self, id: u32, requested: Option<&ActionId>) -> Option<String> {
        let notification = self.cards.iter().chain(&self.hidden).find(|n| n.id == id)?;
        let has = |action: &ActionId| notification.actions.iter().any(|(a, _)| a == action);
        requested
            .filter(|action| has(action))
            .or_else(|| has(&ActionId::Default).then_some(&ActionId::Default))
            .or_else(|| notification.actions.first().map(|(action, _)| action))
            .map(ToString::to_string)
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use cosmic_notifications_util::Hint;

    use super::*;

    fn note(id: u32, app: &str, urgency: u8) -> Notification {
        Notification {
            id,
            app_name: app.to_string(),
            app_icon: String::new(),
            summary: String::new(),
            body: String::new(),
            actions: Vec::new(),
            hints: vec![Hint::Urgency(urgency)],
            expire_timeout: -1,
            // Later ids are newer.
            time: SystemTime::UNIX_EPOCH + Duration::from_secs(id.into()),
        }
    }

    fn ids(state: &State, stack: Stack) -> Vec<u32> {
        state.visible(stack).iter().map(|n| n.id).collect()
    }

    #[test]
    fn urgent_then_newest_come_first_and_one_app_does_not_crowd_others_out() {
        let mut state = State::default();
        state.push(note(1, "mail", 1));
        state.push(note(2, "chat", 1));
        state.push(note(3, "chat", 1));
        state.push(note(4, "chat", 1));
        // Three slots, two per app: the third chat message waits.
        assert_eq!(ids(&state, Stack::Top), [4, 3, 1]);
        state.push(note(5, "disk", 2));
        assert_eq!(ids(&state, Stack::Top), [5, 4, 3]);
    }

    #[test]
    fn a_lone_app_may_fill_every_slot() {
        let mut state = State::default();
        for id in 1..=4 {
            state.push(note(id, "chat", 1));
        }
        assert_eq!(ids(&state, Stack::Top), [4, 3, 2]);
    }

    #[test]
    fn timeouts_follow_the_request_and_the_configured_limit() {
        let mut state = State::default();
        let timeout = |state: &mut State, urgency, requested| {
            let mut notification = note(1, "a", urgency);
            notification.expire_timeout = requested;
            state.push(notification)
        };
        let millis = |n| Some(Duration::from_millis(n));
        assert_eq!(timeout(&mut state, 1, 60_000), millis(5000));
        assert_eq!(timeout(&mut state, 1, 100), millis(100));
        assert_eq!(timeout(&mut state, 1, -1), millis(3000));
        assert_eq!(timeout(&mut state, 2, 60_000), millis(60_000));
        assert_eq!(timeout(&mut state, 2, 0), None);
    }

    #[test]
    fn expired_notifications_stay_activatable_until_closed() {
        let mut state = State::default();
        let mut notification = note(1, "a", 1);
        notification.actions = vec![
            (ActionId::Custom("reply".into()), "Reply".into()),
            (ActionId::Default, String::new()),
        ];
        state.push(notification);
        state.expire(1);
        assert!(state.visible(Stack::Top).is_empty());
        assert_eq!(state.action(1, None).as_deref(), Some("default"));
        let reply = ActionId::Custom("reply".into());
        assert_eq!(state.action(1, Some(&reply)).as_deref(), Some("reply"));
        assert!(state.close(1));
        assert!(!state.close(1));
    }

    #[test]
    fn do_not_disturb_hides_everything_and_urgency_picks_the_layer() {
        let mut state = State::new(NotificationsConfig {
            show_over_fullscreen: UrgencyFilter::UrgentOnly,
            ..Default::default()
        });
        state.push(note(1, "a", 1));
        state.push(note(2, "b", 2));
        assert_eq!(ids(&state, Stack::Top), [1]);
        assert_eq!(ids(&state, Stack::Overlay), [2]);

        let mut config = state.config.clone();
        config.do_not_disturb = true;
        state.set_config(config);
        assert!(state.visible(Stack::Top).is_empty());
        assert!(state.visible(Stack::Overlay).is_empty());
    }
}
