//! Where notifications appear: next to the panel or dock holding the
//! notifications applet.

use cosmic_panel_config::{CosmicPanelConfig, PanelAnchor};
use gpui::layer_shell::Anchor;

const APPLET: &str = "com.system76.CosmicAppletNotifications";

/// Which end of a panel a plugin sits at.
#[derive(Clone, Copy)]
enum Section {
    Start,
    Center,
    End,
}

/// The screen edges for the notification surface. The panel is searched before
/// the dock; without the applet in either, notifications appear at the top.
pub fn anchor(panel: &CosmicPanelConfig, dock: &CosmicPanelConfig) -> Anchor {
    [panel, dock]
        .into_iter()
        .find_map(|config| Some(edges(config.anchor, section(config)?)))
        .unwrap_or(Anchor::TOP)
}

fn section(config: &CosmicPanelConfig) -> Option<Section> {
    let holds_applet = |lists: Vec<Vec<String>>| lists.iter().flatten().any(|id| id == APPLET);
    let wing = |plugins: Option<Vec<String>>| plugins.into_iter().collect::<Vec<_>>();
    if holds_applet(wing(config.plugins_left())) {
        Some(Section::Start)
    } else if holds_applet(wing(config.plugins_right())) {
        Some(Section::End)
    } else if holds_applet(wing(config.plugins_center())) {
        Some(Section::Center)
    } else {
        None
    }
}

fn edges(panel: PanelAnchor, section: Section) -> Anchor {
    let (edge, start, end) = match panel {
        PanelAnchor::Top => (Anchor::TOP, Anchor::LEFT, Anchor::RIGHT),
        PanelAnchor::Bottom => (Anchor::BOTTOM, Anchor::LEFT, Anchor::RIGHT),
        PanelAnchor::Left => (Anchor::LEFT, Anchor::TOP, Anchor::BOTTOM),
        PanelAnchor::Right => (Anchor::RIGHT, Anchor::TOP, Anchor::BOTTOM),
    };
    match section {
        Section::Start => edge | start,
        Section::Center => edge,
        Section::End => edge | end,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_surface_sits_at_the_applets_end_of_its_panel() {
        assert_eq!(
            edges(PanelAnchor::Top, Section::End),
            Anchor::TOP | Anchor::RIGHT
        );
        assert_eq!(
            edges(PanelAnchor::Left, Section::End),
            Anchor::LEFT | Anchor::BOTTOM
        );
        assert_eq!(edges(PanelAnchor::Bottom, Section::Center), Anchor::BOTTOM);
    }
}
