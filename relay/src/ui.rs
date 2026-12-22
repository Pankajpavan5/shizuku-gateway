//! AI-readable UI snapshots and post-action UI diffs.
//!
//! `uiautomator dump` XML is reduced to screen text plus clickable/non-clickable
//! elements. Action tools run a before/after dump inside one shell command and
//! return only the visible change, so an AI can keep acting without another
//! `ui_dump` call.

use std::collections::HashSet;

use crate::{attr, exec_cmd, App, OUT_CAP};

const PRE_MARK: &str = "__RELAY_UI_BEFORE__";
const POST_MARK: &str = "__RELAY_UI_AFTER__";
const SETTLE_SECS: &str = "0.8";

#[derive(Clone, Debug, PartialEq, Eq)]
struct UiElement {
    class: String,
    text: String,
    desc: String,
    resource_id: String,
    clickable: bool,
    actions: Vec<&'static str>,
    flags: Vec<&'static str>,
    bounds: (i64, i64, i64, i64),
    center: (i64, i64),
    label: String,
}

#[derive(Clone)]
struct Snapshot {
    width: i64,
    height: i64,
    rotation: String,
    package: String,
    text: Vec<String>,
    clickable: Vec<UiElement>,
    non_clickable: Vec<UiElement>,
}

#[derive(Clone)]
struct RawNode {
    class: String,
    text: String,
    desc: String,
    resource_id: String,
    package: String,
    clickable: bool,
    long_clickable: bool,
    scrollable: bool,
    checkable: bool,
    checked: bool,
    selected: bool,
    focused: bool,
    password: bool,
    enabled: bool,
    bounds: Option<(i64, i64, i64, i64)>,
    children: Vec<usize>,
}

fn bool_attr(tag: &str, name: &str) -> bool {
    attr(tag, name) == "true"
}

fn parse_bounds(raw: &str) -> Option<(i64, i64, i64, i64)> {
    let raw = raw.trim();
    let inner = raw.strip_prefix('[')?.strip_suffix(']')?;
    let (a, b) = inner.split_once("][")?;
    let (x1, y1) = a.split_once(',')?;
    let (x2, y2) = b.split_once(',')?;
    let x1 = x1.trim().parse().ok()?;
    let y1 = y1.trim().parse().ok()?;
    let x2 = x2.trim().parse().ok()?;
    let y2 = y2.trim().parse().ok()?;
    if x2 <= x1 || y2 <= y1 {
        return None;
    }
    Some((x1, y1, x2, y2))
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

fn descendant_label(raw: &[RawNode], idx: usize) -> String {
    fn walk(raw: &[RawNode], idx: usize, out: &mut Vec<String>) {
        for &child in &raw[idx].children {
            let n = &raw[child];
            for value in [&n.text, &n.desc] {
                if !value.is_empty() && !out.iter().any(|v| v == value) {
                    out.push(value.clone());
                }
            }
            walk(raw, child, out);
        }
    }
    let mut parts = Vec::new();
    walk(raw, idx, &mut parts);
    truncate_chars(&parts.join(" | "), 200)
}

fn parse_nodes(xml: &str) -> (String, Vec<RawNode>) {
    let mut rotation = "0".to_string();
    let mut raw: Vec<RawNode> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();

    for fragment in xml.split("><") {
        let tag = fragment.trim().trim_start_matches('<');
        if tag.is_empty() {
            continue;
        }
        if tag.starts_with('/') || tag.starts_with("</") {
            let name = tag
                .trim_start_matches("</")
                .trim_start_matches('/')
                .trim_end_matches('>');
            if name.starts_with("node") {
                stack.pop();
            }
            continue;
        }
        if tag.starts_with("hierarchy") {
            let r = attr(tag.trim_end_matches('>'), "rotation");
            if !r.is_empty() {
                rotation = r;
            }
            continue;
        }
        if !tag.starts_with("node") {
            continue;
        }
        let self_closing = tag.ends_with('/') || tag.ends_with("/>");
        let inner = tag.trim_end_matches('>').trim_end_matches('/');
        let bounds = parse_bounds(&attr(inner, "bounds"));
        let node = RawNode {
            class: attr(inner, "class")
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_string(),
            text: attr(inner, "text").trim().to_string(),
            desc: attr(inner, "content-desc").trim().to_string(),
            resource_id: attr(inner, "resource-id"),
            package: attr(inner, "package"),
            clickable: bool_attr(inner, "clickable"),
            long_clickable: bool_attr(inner, "long-clickable"),
            scrollable: bool_attr(inner, "scrollable"),
            checkable: bool_attr(inner, "checkable"),
            checked: bool_attr(inner, "checked"),
            selected: bool_attr(inner, "selected"),
            focused: bool_attr(inner, "focused"),
            password: bool_attr(inner, "password"),
            enabled: attr(inner, "enabled") != "false",
            bounds,
            children: Vec::new(),
        };
        let idx = raw.len();
        if let Some(&parent) = stack.last() {
            raw[parent].children.push(idx);
        }
        raw.push(node);
        if !self_closing {
            stack.push(idx);
        }
    }
    (rotation, raw)
}

impl Snapshot {
    fn parse(xml: &str) -> Self {
        let (rotation, raw) = parse_nodes(xml);
        let mut width = 0;
        let mut height = 0;
        let mut package = String::new();
        let mut text = Vec::new();
        let mut seen_text = HashSet::new();
        let mut clickable = Vec::new();
        let mut non_clickable = Vec::new();

        for (idx, node) in raw.iter().enumerate() {
            let Some(bounds) = node.bounds else {
                continue;
            };
            let (x1, y1, x2, y2) = bounds;
            width = width.max(x2);
            height = height.max(y2);
            if package.is_empty() && !node.package.is_empty() {
                package = node.package.clone();
            }
            for value in [&node.text, &node.desc] {
                if !value.is_empty() && seen_text.insert(value.clone()) {
                    text.push(value.clone());
                }
            }
            let has_text = !node.text.is_empty() || !node.desc.is_empty();
            let has_action = node.clickable
                || node.long_clickable
                || node.scrollable
                || node.checkable;
            if !has_text && !has_action {
                continue;
            }
            let mut actions = Vec::new();
            if node.clickable {
                actions.push("tap");
            }
            if node.long_clickable {
                actions.push("long_press");
            }
            if node.scrollable {
                actions.push("scroll");
            }
            if node.checkable {
                actions.push("toggle");
            }
            let mut flags = Vec::new();
            if node.checked {
                flags.push("checked");
            }
            if node.selected {
                flags.push("selected");
            }
            if node.focused {
                flags.push("focused");
            }
            if node.password {
                flags.push("password");
            }
            if !node.enabled {
                flags.push("disabled");
            }
            let mut label = if !node.text.is_empty() {
                node.text.clone()
            } else {
                node.desc.clone()
            };
            if label.is_empty() && node.clickable {
                label = descendant_label(&raw, idx);
            }
            let element = UiElement {
                class: if node.class.is_empty() {
                    "Node".to_string()
                } else {
                    node.class.clone()
                },
                text: node.text.clone(),
                desc: node.desc.clone(),
                resource_id: node.resource_id.clone(),
                clickable: node.clickable,
                actions,
                flags,
                bounds,
                center: ((x1 + x2) / 2, (y1 + y2) / 2),
                label,
            };
            if node.clickable {
                clickable.push(element);
            } else {
                non_clickable.push(element);
            }
        }

        Self {
            width,
            height,
            rotation,
            package,
            text,
            clickable,
            non_clickable,
        }
    }

    fn is_empty(&self) -> bool {
        self.clickable.is_empty() && self.non_clickable.is_empty()
    }
}

fn format_list(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| format!("{v:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_element(ref_id: &str, element: &UiElement, clickable: bool) -> String {
    let pos = if clickable {
        format!("tap=({}, {})", element.center.0, element.center.1)
    } else {
        format!("center=({}, {})", element.center.0, element.center.1)
    };
    let mut line = format!(
        "  [{}] {} {:?} {} bounds=[{}, {}, {}, {}]",
        ref_id,
        element.class,
        element.label,
        pos,
        element.bounds.0,
        element.bounds.1,
        element.bounds.2,
        element.bounds.3
    );
    if !element.actions.is_empty() {
        line.push_str(&format!(" actions=[{}]", format_list(&element.actions)));
    }
    if !element.flags.is_empty() {
        line.push_str(&format!(" flags=[{}]", format_list(&element.flags)));
    }
    if !element.resource_id.is_empty() {
        line.push_str(&format!(" id={:?}", element.resource_id));
    }
    line
}

fn render(snapshot: &Snapshot) -> String {
    let mut lines = vec![
        format!(
            "SCREEN {}x{} rotation={} package={}",
            snapshot.width,
            snapshot.height,
            snapshot.rotation,
            if snapshot.package.is_empty() {
                "?"
            } else {
                &snapshot.package
            }
        ),
        format!("SCREEN TEXT ({})", snapshot.text.len()),
    ];
    for value in &snapshot.text {
        lines.push(format!("  - {value:?}"));
    }
    lines.push(format!(
        "CLICKABLE ({}) - use click({{\"x\":X,\"y\":Y}}) or input({{\"action\":\"tap\",\"x\":X,\"y\":Y}})",
        snapshot.clickable.len()
    ));
    for (i, element) in snapshot.clickable.iter().enumerate() {
        lines.push(render_element(&format!("C{}", i + 1), element, true));
    }
    lines.push(format!("NON-CLICKABLE ({})", snapshot.non_clickable.len()));
    for (i, element) in snapshot.non_clickable.iter().enumerate() {
        lines.push(render_element(&format!("S{}", i + 1), element, false));
    }
    lines.join("\n")
}

pub(crate) fn render_xml(xml: &str) -> String {
    let snapshot = Snapshot::parse(xml);
    if snapshot.is_empty() {
        return String::new();
    }
    render(&snapshot)
}

pub(crate) fn wrap_action_cmd(action_cmd: &str) -> String {
    format!(
        "uiautomator dump /data/local/tmp/.relay_ui_before.xml >/dev/null 2>&1; \
         echo {PRE_MARK}; cat /data/local/tmp/.relay_ui_before.xml 2>/dev/null; echo; \
         {action_cmd}; sleep {SETTLE_SECS}; \
         uiautomator dump /data/local/tmp/.relay_ui_after.xml >/dev/null 2>&1; \
         echo {POST_MARK}; cat /data/local/tmp/.relay_ui_after.xml 2>/dev/null; echo; \
         rm -f /data/local/tmp/.relay_ui_before.xml /data/local/tmp/.relay_ui_after.xml"
    )
}

fn xml_in_chunk(chunk: &str) -> Option<&str> {
    let start = chunk
        .find("<?xml")
        .or_else(|| chunk.find("<hierarchy"))
        .or_else(|| chunk.find("hierarchy rotation"))?;
    let rest = &chunk[start..];
    let end = rest.find("</hierarchy>")? + "</hierarchy>".len();
    Some(&rest[..end])
}

fn split_action_xml(output: &str) -> Option<(&str, &str)> {
    let pre = output.find(PRE_MARK)?;
    let pre_body = &output[pre + PRE_MARK.len()..];
    let post_rel = pre_body.find(POST_MARK)?;
    let post = pre + PRE_MARK.len() + post_rel;
    let before_chunk = &output[pre + PRE_MARK.len()..post];
    let after_chunk = &output[post + POST_MARK.len()..];
    Some((xml_in_chunk(before_chunk)?, xml_in_chunk(after_chunk)?))
}

fn clickable_added_line(element: &UiElement) -> String {
    render_element("NEW", element, true)
}

fn clickable_gone_line(element: &UiElement) -> String {
    let mut line = render_element("GONE", element, true);
    // Keep the old tap point visible; render_element already shows it.
    line = line.replace("tap=", "old_tap=");
    line
}

fn clickable_changed_line(old: &UiElement, new: &UiElement) -> String {
    let mut line = render_element("CHANGED", new, true);
    if old.bounds != new.bounds {
        line = format!(
            "  [MOVED] {} {:?} tap=({}, {}) old_tap=({}, {}) bounds=[{}, {}, {}, {}]",
            new.class,
            new.label,
            new.center.0,
            new.center.1,
            old.center.0,
            old.center.1,
            new.bounds.0,
            new.bounds.1,
            new.bounds.2,
            new.bounds.3
        );
    }
    line
}

fn diff_snapshots(before: &Snapshot, after: &Snapshot, label: &str) -> String {
    let old_text: HashSet<&str> = before.text.iter().map(String::as_str).collect();
    let new_text: HashSet<&str> = after.text.iter().map(String::as_str).collect();
    let added_text: Vec<&str> = after
        .text
        .iter()
        .map(String::as_str)
        .filter(|v| !old_text.contains(v))
        .collect();
    let removed_text: Vec<&str> = before
        .text
        .iter()
        .map(String::as_str)
        .filter(|v| !new_text.contains(v))
        .collect();

    let mut used = vec![false; before.clickable.len()];
    let mut added_clickable = Vec::new();
    let mut changed_clickable = Vec::new();
    let mut unchanged = 0usize;
    for new in &after.clickable {
        let mut best: Option<(usize, i64)> = None;
        for (j, old) in before.clickable.iter().enumerate() {
            if used[j] {
                continue;
            }
            if old.class != new.class || old.resource_id != new.resource_id || old.label != new.label {
                continue;
            }
            let distance = (old.center.0 - new.center.0).abs() + (old.center.1 - new.center.1).abs();
            if best.is_none_or(|(_, d)| distance < d) {
                best = Some((j, distance));
            }
        }
        if let Some((j, _)) = best {
            used[j] = true;
            let old = &before.clickable[j];
            if old.bounds != new.bounds || old.actions != new.actions || old.flags != new.flags {
                changed_clickable.push((old, new));
            } else {
                unchanged += 1;
            }
        } else {
            added_clickable.push(new);
        }
    }
    let gone_clickable: Vec<&UiElement> = before
        .clickable
        .iter()
        .enumerate()
        .filter(|(j, _)| !used[*j])
        .map(|(_, element)| element)
        .collect();

    let mut out = String::new();
    out.push_str(&format!(
        "UI_CHANGE after {label}: screen {}x{} rotation={} package={} (was {}x{} package={})\n",
        after.width,
        after.height,
        after.rotation,
        if after.package.is_empty() { "?" } else { &after.package },
        before.width,
        before.height,
        if before.package.is_empty() { "?" } else { &before.package },
    ));
    if before.package != after.package {
        out.push_str(&format!(
            "  PACKAGE: {} -> {}\n",
            if before.package.is_empty() { "?" } else { &before.package },
            if after.package.is_empty() { "?" } else { &after.package },
        ));
    }
    if before.width != after.width || before.height != after.height || before.rotation != after.rotation {
        out.push_str(&format!(
            "  SCREEN: {}x{} rotation={} -> {}x{} rotation={}\n",
            before.width,
            before.height,
            before.rotation,
            after.width,
            after.height,
            after.rotation
        ));
    }

    if added_text.is_empty()
        && removed_text.is_empty()
        && added_clickable.is_empty()
        && changed_clickable.is_empty()
        && gone_clickable.is_empty()
        && before.package == after.package
    {
        out.push_str("  NO VISIBLE UI CHANGE: screen text and clickable elements are unchanged.\n");
    } else {
        if !added_text.is_empty() {
            out.push_str(&format!("  ADDED TEXT ({}):\n", added_text.len()));
            for value in added_text {
                out.push_str(&format!("    - {value:?}\n"));
            }
        }
        if !removed_text.is_empty() {
            out.push_str(&format!("  REMOVED TEXT ({}):\n", removed_text.len()));
            for value in removed_text {
                out.push_str(&format!("    - {value:?}\n"));
            }
        }
        if !added_clickable.is_empty() {
            out.push_str(&format!("  CLICKABLE ADDED ({}):\n", added_clickable.len()));
            for element in added_clickable {
                out.push_str(&format!("    {}\n", clickable_added_line(element).trim_start()));
            }
        }
        if !changed_clickable.is_empty() {
            out.push_str(&format!(
                "  CLICKABLE CHANGED ({}):\n",
                changed_clickable.len()
            ));
            for (old, new) in changed_clickable {
                out.push_str(&format!(
                    "    {}\n",
                    clickable_changed_line(old, new).trim_start()
                ));
            }
        }
        if !gone_clickable.is_empty() {
            out.push_str(&format!("  CLICKABLE GONE ({}):\n", gone_clickable.len()));
            for element in gone_clickable {
                out.push_str(&format!("    {}\n", clickable_gone_line(element).trim_start()));
            }
        }
        if unchanged > 0 {
            out.push_str(&format!(
                "  UNCHANGED CLICKABLE: {unchanged} (old tap points stay valid)\n"
            ));
        }
    }
    out.push_str("  NOTE: this is the UI state after the action; no need to call ui_dump again for this change.\n");
    out
}

pub(crate) fn format_action_output(output: &str, label: &str) -> String {
    let Some((before_xml, after_xml)) = split_action_xml(output) else {
        return format!(
            "UI_CHANGE after {label}: could not read before/after UI dump (screen may be locked or animating). Action ran; call ui_dump if you need a fresh snapshot."
        );
    };
    let before = Snapshot::parse(before_xml);
    let after = Snapshot::parse(after_xml);
    if before.is_empty() || after.is_empty() {
        return format!(
            "UI_CHANGE after {label}: UI dump failed before or after the action (screen may be locked or animating). Action ran; call ui_dump if you need a fresh snapshot."
        );
    }
    diff_snapshots(&before, &after, label)
}

pub(crate) async fn run_action_with_diff(
    st: &App,
    dev: Option<&str>,
    action_cmd: &str,
    secs: u64,
    label: &str,
) -> Result<String, String> {
    let cmd = wrap_action_cmd(action_cmd);
    let out = exec_cmd(st, dev, &cmd, secs, OUT_CAP).await?;
    Ok(format_action_output(&out, label))
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML_A: &str = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.test" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,0][1080,2340]"><node index="0" text="Open" resource-id="btn_open" class="android.widget.Button" package="com.test" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[100,200][300,300]" /><node index="1" text="Old title" resource-id="" class="android.widget.TextView" package="com.test" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[100,400][500,500]" /></node></hierarchy>"#;

    const XML_B: &str = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.test" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,0][1080,2340]"><node index="0" text="Open" resource-id="btn_open" class="android.widget.Button" package="com.test" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[100,200][300,300]" /><node index="1" text="New title" resource-id="title" class="android.widget.TextView" package="com.test" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[100,400][500,500]" /><node index="2" text="Continue" resource-id="btn_continue" class="android.widget.Button" package="com.test" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[200,800][800,900]" /></node></hierarchy>"#;

    #[test]
    fn renders_ai_readable_snapshot() {
        let out = render_xml(XML_A);
        assert!(out.contains("SCREEN 1080x2340 rotation=0 package=com.test"), "{out}");
        assert!(out.contains("SCREEN TEXT (2)"), "{out}");
        assert!(out.contains("CLICKABLE (1) - use click"), "{out}");
        assert!(out.contains("TextView") || out.contains("Button"), "{out}");
        assert!(out.contains("\"Open\""), "{out}");
        assert!(out.contains("tap=(200, 250)"), "{out}");
        assert!(out.contains("NON-CLICKABLE (1)"), "{out}");
        assert!(out.contains("Old title"), "{out}");
    }

    #[test]
    fn diff_reports_after_tap_changes() {
        let output = format!("{PRE_MARK}\n{XML_A}\n{POST_MARK}\n{XML_B}\n");
        let diff = format_action_output(&output, "click(200,250)");
        assert!(diff.contains("UI_CHANGE after click(200,250)"), "{diff}");
        assert!(diff.contains("ADDED TEXT"), "{diff}");
        assert!(diff.contains("New title"), "{diff}");
        assert!(diff.contains("Continue"), "{diff}");
        assert!(diff.contains("CLICKABLE ADDED"), "{diff}");
        assert!(diff.contains("tap=(500, 850)"), "{diff}");
        assert!(diff.contains("UNCHANGED CLICKABLE: 1"), "{diff}");
        assert!(diff.contains("no need to call ui_dump again"), "{diff}");
    }

    #[test]
    fn diff_reports_no_change_and_moved_clickable() {
        let output = format!("{PRE_MARK}\n{XML_A}\n{POST_MARK}\n{XML_A}\n");
        let same = format_action_output(&output, "click(1,2)");
        assert!(same.contains("NO VISIBLE UI CHANGE"), "{same}");

        let moved = XML_A.replace("[100,200][300,300]", "[100,210][300,310]");
        let output = format!("{PRE_MARK}\n{XML_A}\n{POST_MARK}\n{moved}\n");
        let diff = format_action_output(&output, "scroll(down)");
        assert!(diff.contains("[MOVED]"), "{diff}");
        assert!(diff.contains("old_tap=(200, 250)"), "{diff}");
        assert!(diff.contains("tap=(200, 260)"), "{diff}");
    }

    #[test]
    fn action_wrap_includes_before_after_and_cleanup() {
        let cmd = wrap_action_cmd("input tap 10 20");
        assert!(cmd.contains("input tap 10 20"), "{cmd}");
        assert!(cmd.contains(PRE_MARK), "{cmd}");
        assert!(cmd.contains(POST_MARK), "{cmd}");
        assert!(cmd.contains("rm -f /data/local/tmp/.relay_ui_before.xml"), "{cmd}");
        assert!(cmd.len() < 800, "approval command limit: {}", cmd.len());
    }
}
