use chrono::{DateTime, FixedOffset, NaiveTime, TimeZone, Weekday};
use ratatui::{
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
    Frame,
};

use crate::ipc::{AutomationView, WorktreeView};
use crate::project_config::AgentSettings;
use crate::scheduler::config::Automation;
use crate::ui::grid::{fit_spans, pad, row_glyph, scroll_offset, short_folder, status_label};

const NAME_W: usize = 16;
const PROJECT_W: usize = 9;
const SCHEDULE_W: usize = 21;

pub struct AutomationsData<'a, Tz: TimeZone> {
    pub automations: &'a [AutomationView],
    pub rules: &'a [Automation],
    pub worktrees: &'a [WorktreeView],
    pub compact: bool,
    pub tz: Tz,
}

#[derive(Default)]
pub struct AutomationsView {
    pub selected: usize,
    scroll: usize,
}

impl AutomationsView {
    pub fn render<Tz: TimeZone>(
        &mut self,
        frame: &mut Frame,
        list: Rect,
        detail: Rect,
        data: &AutomationsData<Tz>,
    ) where
        Tz::Offset: std::fmt::Display,
    {
        if data.automations.is_empty() {
            frame.render_widget(
                Paragraph::new(
                    " No automations.  Add [[automations]] to the global config.toml (e to edit).",
                )
                .style(Style::default().fg(Color::DarkGray)),
                list,
            );
            return;
        }
        self.selected = self.selected.min(data.automations.len() - 1);
        let lines = list_lines(data, self.selected, list.width as usize);
        let start = self.selected * 2;
        self.scroll = scroll_offset(
            self.scroll,
            (start, start + 1),
            lines.len(),
            list.height as usize,
        );
        frame.render_widget(Paragraph::new(lines).scroll((self.scroll as u16, 0)), list);

        let [body, hint] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(detail);
        let view = &data.automations[self.selected];
        let block = Block::default()
            .title(format!(" {} ", view.name))
            .title_alignment(Alignment::Center)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        frame.render_widget(Paragraph::new(detail_lines(data, view)).block(block), body);
        frame.render_widget(
            Line::styled(
                " r run now · ⏎ open the run's worktree · e edit config",
                Style::default().fg(Color::DarkGray),
            ),
            hint,
        );
    }
}

fn agent_line(agent: &AgentSettings) -> String {
    let mut parts = Vec::new();
    if agent.args.is_some() {
        parts.push("own args");
    }
    if agent.continue_args.is_some() {
        parts.push("own continue args");
    }
    if !agent.karazhan_mcp {
        parts.push("no karazhan MCP");
    }
    parts.join(" · ")
}

fn rule_for<'a>(rules: &'a [Automation], name: &str) -> Option<&'a Automation> {
    rules.iter().find(|r| r.name == name)
}

/// DISCLAIMER: the config's `enabled` wins over the daemon's, which lags a toggle by up
/// to one 30s reload.
pub fn is_enabled(rules: &[Automation], view: &AutomationView) -> bool {
    rule_for(rules, &view.name).map_or(view.enabled, |r| r.enabled)
}

fn next_run<Tz: TimeZone>(data: &AutomationsData<Tz>, view: &AutomationView) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match view.next_run {
        _ if view.on_trigger => "on trigger".to_string(),
        Some(t) if is_enabled(data.rules, view) => when(t, &data.tz),
        _ => "off".to_string(),
    }
}

fn schedule(rule: &Automation, days: fn(&[Weekday]) -> String, sep: &str) -> String {
    if rule.on_trigger() {
        return "on trigger".to_string();
    }
    format!("{}{sep}{}", days(&rule.days), times(&rule.at))
}

pub fn days_short(days: &[Weekday]) -> String {
    use Weekday::*;
    match days {
        [Mon, Tue, Wed, Thu, Fri, Sat, Sun] => "daily".to_string(),
        [Mon, Tue, Wed, Thu, Fri] => "weekdays".to_string(),
        [Sat, Sun] => "weekends".to_string(),
        _ => days_long(days),
    }
}

pub fn days_long(days: &[Weekday]) -> String {
    days.iter()
        .map(|d| d.to_string().to_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn times(at: &[NaiveTime]) -> String {
    at.iter()
        .map(|t| t.format("%H:%M").to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn when<Tz: TimeZone>(t: DateTime<FixedOffset>, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    t.with_timezone(tz).format("%a %H:%M").to_string()
}

pub fn last_run<Tz: TimeZone>(view: &AutomationView, tz: &Tz) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let (Some(outcome), Some(at)) = (&view.last_outcome, view.last_outcome_at) else {
        return None;
    };
    let (kind, outcome) = match outcome.strip_prefix("manual run: ") {
        Some(rest) => ("manual", rest),
        None => ("scheduled", outcome.as_str()),
    };
    Some(format!("{} {kind} · {outcome}", when(at, tz)))
}

fn last_line<Tz: TimeZone>(view: &AutomationView, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    last_run(view, tz).map_or_else(|| "└ never run".to_string(), |r| format!("└ last: {r}"))
}

pub fn runs(name: &str, worktrees: &[WorktreeView]) -> Vec<usize> {
    let nil = uuid::Uuid::nil();
    let folder = crate::daemon::worktree_folder(Some(name), nil);
    let prefix = folder.trim_end_matches(&nil.to_string());
    let mut runs: Vec<usize> = (0..worktrees.len())
        .filter(|&i| {
            worktrees[i]
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(prefix))
                .is_some_and(|rest| uuid::Uuid::parse_str(rest).is_ok())
        })
        .collect();
    runs.sort_by_key(|&i| std::cmp::Reverse(worktrees[i].created_at));
    runs
}

fn list_lines<Tz: TimeZone>(
    data: &AutomationsData<Tz>,
    selected: usize,
    width: usize,
) -> Vec<Line<'static>>
where
    Tz::Offset: std::fmt::Display,
{
    let mut lines = Vec::new();
    for (i, view) in data.automations.iter().enumerate() {
        let is_selected = i == selected;
        let base = if is_selected {
            Style::default().bg(Color::DarkGray)
        } else {
            Style::default()
        };
        let dim = base.fg(if is_selected {
            Color::Gray
        } else {
            Color::DarkGray
        });
        let schedule = rule_for(data.rules, &view.name)
            .map(|r| schedule(r, days_short, " "))
            .unwrap_or_default();
        let next = next_run(data, view);
        let glyph_color = if is_enabled(data.rules, view) {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let mut spans = vec![
            Span::styled(
                if is_selected { "› " } else { "  " },
                base.fg(Color::White).add_modifier(Modifier::BOLD),
            ),
            Span::styled("⏱ ", base.fg(glyph_color)),
            Span::styled(
                format!("{} ", pad(&view.name, NAME_W)),
                if is_selected {
                    base.fg(Color::White).add_modifier(Modifier::BOLD)
                } else {
                    base
                },
            ),
        ];
        if !data.compact {
            spans.push(Span::styled(
                format!("{} ", pad(&view.project, PROJECT_W)),
                dim,
            ));
            spans.push(Span::styled(
                format!("{} ", pad(&schedule, SCHEDULE_W)),
                base,
            ));
        }
        spans.push(Span::styled(next, base.fg(glyph_color)));
        lines.push(full_width(spans, base, width));
        let mut second = vec![Span::styled(
            format!("     {}", last_line(view, &data.tz)),
            dim,
        )];
        if view.waiting > 0 {
            second.push(Span::styled(
                format!(" · {} waiting", view.waiting),
                base.fg(Color::Yellow),
            ));
        }
        lines.push(full_width(second, base, width));
    }
    lines
}

fn full_width(spans: Vec<Span<'static>>, base: Style, width: usize) -> Line<'static> {
    let mut spans = fit_spans(spans, width);
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    spans.push(Span::styled(" ".repeat(width.saturating_sub(used)), base));
    Line::from(spans)
}

fn detail_lines<Tz: TimeZone>(
    data: &AutomationsData<Tz>,
    view: &AutomationView,
) -> Vec<Line<'static>>
where
    Tz::Offset: std::fmt::Display,
{
    let dim = Style::default().fg(Color::DarkGray);
    let kv = |key: &str, value: String| {
        Line::from(vec![
            Span::styled(format!("{key:<13}"), dim),
            Span::raw(value),
        ])
    };
    let (state, color) = if is_enabled(data.rules, view) {
        ("enabled", Color::Green)
    } else {
        ("disabled", Color::DarkGray)
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!("⏱ {}", view.name),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  {state}"), Style::default().fg(color)),
        ]),
        Line::raw(""),
        kv("project", view.project.clone()),
    ];
    match rule_for(data.rules, &view.name) {
        None => lines.push(Line::styled(
            "settings not in this TUI's config; restart karazhan to reload it",
            dim,
        )),
        Some(rule) => {
            lines.push(kv(
                "prompt",
                format!("{}  (.karazhan/prompts/{}.md)", rule.prompt, rule.prompt),
            ));
            lines.push(kv("schedule", schedule(rule, days_long, " at ")));
            lines.push(kv(
                "runs only if",
                match rule.when {
                    Some(_) => format!(
                        "a shell check passes (timeout {}s)",
                        rule.when_timeout.as_secs()
                    ),
                    None => "always".to_string(),
                },
            ));
            lines.push(if rule.on_trigger() {
                kv(
                    "run key",
                    format!("continues its worktree for {} h", rule.key_for.num_hours()),
                )
            } else {
                kv(
                    "catch-up",
                    format!("{} min after a missed slot", rule.catch_up.num_minutes()),
                )
            });
            lines.push(kv(
                "cleanup",
                format!("finished runs kept {} days", rule.keep_for.num_days()),
            ));
            if let Some(agent) = &rule.agent {
                lines.push(kv("agent", agent_line(agent)));
            }
            if !rule.setup {
                lines.push(kv("setup", "skipped".to_string()));
            }
            if let Some(max) = rule.max_running {
                lines.push(kv("max running", max.to_string()));
            }
            if view.waiting > 0 || rule.max_running.is_some() || rule.wait_for_when {
                lines.push(kv(
                    "waiting",
                    format!(
                        "{} (each kept {} h)",
                        view.waiting,
                        rule.wait_for.num_hours()
                    ),
                ));
            }
        }
    }
    lines.push(kv(
        "last run",
        last_run(view, &data.tz).unwrap_or_else(|| "never".to_string()),
    ));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "RUNS",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    let runs = runs(&view.name, data.worktrees);
    if runs.is_empty() {
        lines.push(Line::styled("  no worktrees from this automation", dim));
    }
    for i in runs {
        let wt = &data.worktrees[i];
        let (glyph, color) = row_glyph(wt, 0);
        let folder = wt
            .path
            .file_name()
            .map(|n| short_folder(&n.to_string_lossy()))
            .unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled(format!("  {glyph} "), Style::default().fg(color)),
            Span::raw(format!(
                "{}  ",
                wt.created_at.with_timezone(&data.tz).format("%a %H:%M")
            )),
            Span::styled(format!("{folder}  "), dim),
            Span::styled(status_label(&wt.status), Style::default().fg(color)),
        ]));
    }
    lines.push(kv("  next", next_run(data, view)));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::config::{compile, AutomationRule};
    use crate::ui::grid::tests::wv;
    use crate::worktree::WorktreeStatus;
    use std::path::PathBuf;

    fn utc() -> FixedOffset {
        FixedOffset::east_opt(0).unwrap()
    }

    fn at(d: u32, h: u32) -> DateTime<FixedOffset> {
        utc().with_ymd_and_hms(2026, 12, d, h, 0, 0).unwrap()
    }

    fn view(outcome: Option<&str>) -> AutomationView {
        AutomationView {
            name: "scout".into(),
            project: "core".into(),
            enabled: true,
            on_trigger: false,
            next_run: Some(at(9, 9)),
            last_fired: Some(at(7, 9)),
            last_outcome: outcome.map(str::to_string),
            last_outcome_at: outcome.map(|_| at(8, 13)),
            waiting: 0,
        }
    }

    fn rule(days: &[&str], when: Option<&str>) -> Automation {
        compile(&[AutomationRule {
            name: "scout".into(),
            project: "core".into(),
            prompt: "scout".into(),
            days: days.iter().map(|d| d.to_string()).collect(),
            at: vec!["09:00".into(), "13:00".into()],
            when: when.map(str::to_string),
            ..Default::default()
        }])
        .remove(0)
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.to_string()).collect()
    }

    #[test]
    fn schedules_read_as_words() {
        let days = |d: &[&str]| rule(d, None).days;
        assert_eq!(days_short(&days(&[])), "daily");
        assert_eq!(
            days_short(&days(&["mon", "tue", "wed", "thu", "fri"])),
            "weekdays"
        );
        assert_eq!(days_short(&days(&["sat", "sun"])), "weekends");
        assert_eq!(days_short(&days(&["mon", "thu"])), "mon thu");
        assert_eq!(
            days_long(&days(&["mon", "tue", "wed", "thu", "fri"])),
            "mon tue wed thu fri"
        );
        assert_eq!(times(&rule(&[], None).at), "09:00, 13:00");
    }

    #[test]
    fn last_line_tells_manual_from_scheduled() {
        assert_eq!(last_line(&view(None), &utc()), "└ never run");
        assert_eq!(
            last_line(&view(Some("started")), &utc()),
            "└ last: Tue 13:00 scheduled · started"
        );
        assert_eq!(
            last_line(
                &view(Some("manual run: condition not met: `when` exit 1")),
                &utc()
            ),
            "└ last: Tue 13:00 manual · condition not met: `when` exit 1"
        );
    }

    #[test]
    fn runs_are_the_worktrees_in_this_automations_folders_newest_first() {
        let folder = |f: &str, h: u32| WorktreeView {
            path: PathBuf::from(format!("/wt/core/{f}")),
            created_at: at(8, h).into(),
            ..wv("core", f)
        };
        let id = "1a2b3c4d-0000-4000-8000-000000000000";
        let wts = vec![
            folder(&format!("auto-scout-{id}"), 9),
            folder(&format!("auto-scout-nightly-{id}"), 10),
            folder(&format!("kara-{id}"), 11),
            folder(&format!("auto-scout-{}", id.replace('1', "2")), 13),
        ];
        assert_eq!(runs("scout", &wts), [3, 0]);
        assert_eq!(runs("scout nightly", &wts), [1]);
    }

    #[test]
    fn detail_shows_settings_without_the_when_command_and_lists_runs() {
        let rules = vec![rule(
            &["mon", "tue", "wed", "thu", "fri"],
            Some("curl -fs http://private-host/ready"),
        )];
        let mut run = wv("core", "Mon 09:00 scout");
        run.path = PathBuf::from("/wt/core/auto-scout-1a2b3c4d-0000-4000-8000-000000000000");
        run.created_at = at(7, 9).into();
        run.status = WorktreeStatus::NeedsReview;
        let wts = [run];
        let automations = [view(Some("started"))];
        let data = AutomationsData {
            automations: &automations,
            rules: &rules,
            worktrees: &wts,
            compact: false,
            tz: utc(),
        };
        let lines: Vec<String> = detail_lines(&data, &automations[0])
            .iter()
            .map(text)
            .collect();
        assert_eq!(
            lines,
            [
                "⏱ scout  enabled",
                "",
                "project      core",
                "prompt       scout  (.karazhan/prompts/scout.md)",
                "schedule     mon tue wed thu fri at 09:00, 13:00",
                "runs only if a shell check passes (timeout 10s)",
                "catch-up     120 min after a missed slot",
                "cleanup      finished runs kept 3 days",
                "last run     Tue 13:00 scheduled · started",
                "",
                "RUNS",
                "  ◆ Mon 09:00  auto-scout-1a2b3c4d  needs review",
                "  next       Wed 09:00",
            ]
        );
        assert!(!lines.concat().contains("private-host"));
    }

    #[test]
    fn list_rows_show_schedule_next_run_and_the_last_outcome() {
        let rules = vec![rule(&["mon", "tue", "wed", "thu", "fri"], None)];
        let mut off = view(None);
        off.name = "nightly".into();
        off.enabled = false;
        off.next_run = None;
        let automations = [view(Some("started")), off];
        let data = AutomationsData {
            automations: &automations,
            rules: &rules,
            worktrees: &[],
            compact: false,
            tz: utc(),
        };
        let lines: Vec<String> = list_lines(&data, 0, 70)
            .iter()
            .map(|l| text(l).trim_end().to_string())
            .collect();
        assert_eq!(
            lines,
            [
                "› ⏱ scout            core      weekdays 09:00, 13:00 Wed 09:00",
                "     └ last: Tue 13:00 scheduled · started",
                "  ⏱ nightly          core                            off",
                "     └ never run",
            ]
        );
        let compact = AutomationsData {
            compact: true,
            ..data
        };
        assert_eq!(
            text(&list_lines(&compact, 0, 31)[0]),
            "› ⏱ scout            Wed 09:00 "
        );
    }

    #[test]
    fn a_trigger_only_automation_shows_on_trigger() {
        let mut r = rule(&[], None);
        r.at.clear();
        r.days.clear();
        let rules = vec![r];
        let mut v = view(None);
        v.on_trigger = true;
        v.next_run = None;
        let automations = [v];
        let data = AutomationsData {
            automations: &automations,
            rules: &rules,
            worktrees: &[],
            compact: false,
            tz: utc(),
        };
        assert_eq!(
            text(&list_lines(&data, 0, 70)[0]).trim_end(),
            "› ⏱ scout            core      on trigger            on trigger"
        );
        let detail: Vec<String> = detail_lines(&data, &automations[0])
            .iter()
            .map(text)
            .collect();
        assert!(detail.contains(&"schedule     on trigger".to_string()));
        assert!(!detail.concat().contains("catch-up"));
        assert!(detail.contains(&"run key      continues its worktree for 4 h".to_string()));
        assert_eq!(detail.last().unwrap(), "  next       on trigger");
    }

    #[test]
    fn waiting_runs_and_agent_settings_render() {
        use ratatui::{backend::TestBackend, Terminal};
        let rules = compile(&[AutomationRule {
            name: "scout".into(),
            project: "core".into(),
            prompt: "scout".into(),
            karazhan_mcp: Some(false),
            agent_args: Some(vec!["--permission-mode".into(), "plan".into()]),
            setup: Some(false),
            max_running: Some(2),
            ..Default::default()
        }]);
        let mut v = view(Some("manual run: queued: earlier runs are waiting"));
        v.on_trigger = true;
        v.waiting = 3;
        let automations = [v];
        let data = AutomationsData {
            automations: &automations,
            rules: &rules,
            worktrees: &[],
            compact: false,
            tz: utc(),
        };
        let mut terminal = Terminal::new(TestBackend::new(140, 20)).unwrap();
        terminal
            .draw(|frame| {
                let [list, detail] =
                    Layout::horizontal([Constraint::Length(80), Constraint::Min(0)])
                        .areas(frame.area());
                AutomationsView::default().render(frame, list, detail, &data);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        let screen = rows.join("\n");
        assert!(
            rows[1].contains(
                "└ last: Tue 13:00 manual · queued: earlier runs are waiting · 3 waiting"
            ),
            "{screen}"
        );
        for want in [
            "agent        own args · no karazhan MCP",
            "setup        skipped",
            "max running  2",
            "waiting      3 (each kept 24 h)",
        ] {
            assert!(screen.contains(want), "{want}\n{screen}");
        }
    }

    #[test]
    fn a_toggle_in_the_config_shows_before_the_daemon_reloads() {
        let mut disabled = rule(&[], None);
        disabled.enabled = false;
        let rules = vec![disabled];
        let automations = [view(None)];
        let data = AutomationsData {
            automations: &automations,
            rules: &rules,
            worktrees: &[],
            compact: false,
            tz: utc(),
        };
        let row = text(&list_lines(&data, 0, 70)[0]);
        assert!(row.trim_end().ends_with(" off"), "{row}");
        let detail = detail_lines(&data, &automations[0]);
        assert_eq!(text(&detail[0]), "⏱ scout  disabled");
        assert_eq!(text(detail.last().unwrap()), "  next       off");
    }
}
