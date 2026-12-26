// SPDX-License-Identifier: MPL-2.0

//! Material Design Icons exposed to the web UI from the shared Rust crate.

use std::collections::BTreeMap;

/// Map of icon keys used by the front end to Material Design SVG path data.
#[must_use]
pub fn icon_map() -> BTreeMap<&'static str, &'static str> {
    let mut icons = BTreeMap::new();
    icons.insert("bugOutline", material_design_icons::BUG_OUTLINE);
    icons.insert("pullRequest", material_design_icons::SOURCE_MERGE);
    icons.insert("label", material_design_icons::LABEL);
    icons.insert("assignee", material_design_icons::ACCOUNT);
    icons.insert("assigneeOutline", material_design_icons::ACCOUNT_OUTLINE);
    icons.insert("approved", material_design_icons::CHECK_CIRCLE);
    icons.insert("draft", material_design_icons::PENCIL);
    icons.insert("calendar", material_design_icons::CALENDAR);
    icons.insert("branch", material_design_icons::SOURCE_BRANCH);
    icons.insert("home", material_design_icons::HOME);
    icons.insert("discover", material_design_icons::COMPASS);
    icons.insert("projects", material_design_icons::FOLDER_OUTLINE);
    icons.insert("workflows", material_design_icons::PLAY_CIRCLE);
    icons.insert("dismissed", material_design_icons::EYE_OFF);
    icons.insert("restore", material_design_icons::EYE);
    icons.insert("sources", material_design_icons::LINK);
    icons.insert("key", material_design_icons::KEY);
    icons.insert("email", material_design_icons::EMAIL_OUTLINE);
    icons.insert("back", material_design_icons::ARROW_LEFT);
    icons.insert("refresh", material_design_icons::REFRESH);
    icons.insert("close", material_design_icons::CLOSE);
    icons.insert("openNew", material_design_icons::OPEN_IN_NEW);
    icons.insert("play", material_design_icons::PLAY);
    icons.insert("script", material_design_icons::SCRIPT_TEXT);
    icons.insert("plus", material_design_icons::PLUS);
    icons.insert("settings", material_design_icons::COG_OUTLINE);
    icons.insert("audit", material_design_icons::HISTORY);
    icons.insert("approvals", material_design_icons::CLIPBOARD_CHECK_OUTLINE);
    icons.insert("ai", material_design_icons::ROBOT_OUTLINE);
    icons.insert("actions", material_design_icons::DOTS_HORIZONTAL);
    icons.insert("star", material_design_icons::STAR);
    icons.insert("starOutline", material_design_icons::STAR_OUTLINE);
    icons
}
