use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Gauge, List, ListItem, Paragraph, Row, Table, TableState, Tabs,
    Wrap,
};
use ratatui::Frame;

use crate::tui::app::{ConnectionState, FileMode, Modal, OutputKind, Screen, State};

/// Pure view: draw the whole app state into a frame. No side effects.
pub fn view(state: &State, frame: &mut Frame) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(5),
            Constraint::Length(2),
        ])
        .split(area);

    draw_header(state, frame, chunks[0]);
    match state.screen {
        Screen::Connections => draw_connections(state, frame, chunks[1]),
        Screen::Dashboard => draw_dashboard(state, frame, chunks[1]),
        Screen::Shell => draw_shell(state, frame, chunks[1]),
        Screen::Files => draw_files(state, frame, chunks[1]),
        Screen::Processes => draw_processes(state, frame, chunks[1]),
        Screen::Services => draw_services(state, frame, chunks[1]),
        Screen::Moduled => draw_moduled(state, frame, chunks[1]),
        Screen::Logs => draw_logs(state, frame, chunks[1]),
        Screen::Help => draw_help(state, frame, chunks[1]),
        Screen::Settings => draw_settings(state, frame, chunks[1]),
    }
    draw_footer(state, frame, chunks[2]);

    if state.show_help_overlay {
        let popup = centered_rect(88, 80, area);
        frame.render_widget(Clear, popup);
        frame.render_widget(help_widget(), popup);
    }
    if let Some(modal) = &state.modal {
        draw_modal(modal, frame, area);
    }
    if let Some(input) = &state.palette {
        let popup = Rect {
            x: area.x + area.width / 10,
            y: area.y + area.height.saturating_sub(4),
            width: area.width.saturating_sub(area.width / 5),
            height: 3,
        };
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .title("Command palette (:help, :files, :connect NAME, :screen N)");
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        frame.render_widget(Paragraph::new(format!(":{input}")), inner);
        frame.set_cursor_position((inner.x + 1 + input.chars().count() as u16, inner.y));
    }
}

fn draw_header(state: &State, frame: &mut Frame, area: Rect) {
    let (status, color) = match &state.connection {
        ConnectionState::Disconnected => ("disconnected".to_string(), Color::DarkGray),
        ConnectionState::Connecting { profile } => {
            (format!("connecting to {profile}"), Color::Yellow)
        }
        ConnectionState::Connected {
            profile,
            transport,
            encryption,
        } => (
            format!("{profile} · {transport} · {encryption}"),
            Color::Green,
        ),
    };
    let title = Line::from(vec![
        Span::styled(
            " pilot ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(status, Style::default().fg(color)),
        Span::raw("  "),
        Span::styled(
            format!("id {}", short_fingerprint(&state.identity_fingerprint)),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    let tabs = Tabs::new(
        Screen::ALL
            .iter()
            .map(|s| Line::from(format!("{} {}", s.key_hint(), s.title()))),
    )
    .select(Some(state.screen.index()))
    .highlight_style(
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )
    .divider(" ");
    let block = Block::default().borders(Borders::BOTTOM).title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(tabs, inner);
}

fn draw_footer(state: &State, frame: &mut Frame, area: Rect) {
    let (session, connection) = match &state.connection {
        ConnectionState::Connected {
            profile,
            transport,
            encryption,
        } => (
            format!("{profile} [{transport}]"),
            format!("ENC {encryption}"),
        ),
        ConnectionState::Connecting { profile } => {
            (format!("{profile} [connecting]"), "ENC pending".into())
        }
        ConnectionState::Disconnected => ("no session".into(), "no session".into()),
    };
    let line = Line::from(vec![
        Span::styled("status: ", Style::default().fg(Color::DarkGray)),
        Span::raw(truncate(&state.status, 52)),
        Span::raw("  "),
        Span::styled(truncate(&session, 40), Style::default().fg(Color::Cyan)),
        Span::raw("  "),
        Span::styled(connection, Style::default().fg(Color::Green)),
    ]);
    let hints = Line::from(Span::styled(
        hints(state),
        Style::default().fg(Color::DarkGray),
    ));
    frame.render_widget(
        Paragraph::new(vec![line, hints]).block(Block::default().borders(Borders::TOP)),
        area,
    );
}

fn hints(state: &State) -> String {
    if state.modal.is_some() {
        return "enter/y confirm   n/esc cancel   ↑↓ navigate".into();
    }
    if state.palette.is_some() {
        return "enter run command   esc close".into();
    }
    if state.show_help_overlay {
        return "press ? or esc to close help".into();
    }
    match state.screen {
        Screen::Connections => {
            "enter connect  n new  e edit  d delete  t test  / filter  ? help  : palette  q quit".into()
        }
        Screen::Dashboard => "r refresh  x disconnect  1-9 screens  tab next  ? help  : palette".into(),
        Screen::Shell => {
            "enter run  ctrl-c cancel  ctrl-l clear  ↑↓ history  PgUp/PgDn scroll  q back".into()
        }
        Screen::Files => match state.files.mode {
            FileMode::Browse => {
                "enter open  e edit  r refresh  R rename  d delete  n mkdir  g get  u put  h hidden  s sort  / filter".into()
            }
            FileMode::View => "e edit  j/k scroll  esc back  q back".into(),
            FileMode::Edit => "ctrl-s save  esc discard  arrows move  enter newline".into(),
        },
        Screen::Processes => {
            "r refresh  s sort  / filter  k TERM  K KILL  i INT  enter details  q back".into()
        }
        Screen::Services => {
            "r refresh  s start  S stop  R restart  d details  / filter  q back".into()
        }
        Screen::Moduled => {
            "r refresh  s start  x stop  R restart  l logs  enter details  / filter  q back".into()
        }
        Screen::Logs => {
            "o open source  r reopen  f follow  / filter  c clear  w save  PgUp/PgDn scroll  esc close".into()
        }
        Screen::Help => "1-9 screens  tab next  q back  : palette".into(),
        Screen::Settings => "↑↓ select pinned key  x clear pin  q back".into(),
    }
}

fn draw_connections(state: &State, frame: &mut Frame, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(area);
    let profiles = state.filtered_profiles();
    let items: Vec<ListItem> = profiles
        .iter()
        .map(|profile| {
            let badge = match profile.transport.kind() {
                "ssh" => "[ssh]",
                _ => "[direct]",
            };
            let pin = if profile.transport.server_public_key().is_some() {
                " pinned"
            } else if profile.transport.kind() == "direct" {
                " unpinned"
            } else {
                ""
            };
            let active = state
                .connection
                .profile()
                .map(|p| p == profile.name)
                .unwrap_or(false);
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(badge, Style::default().fg(Color::Cyan)),
                    Span::raw(" "),
                    Span::styled(
                        profile.name.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    if active {
                        Span::styled(" ● live", Style::default().fg(Color::Green))
                    } else {
                        Span::raw("")
                    },
                ]),
                Line::from(vec![
                    Span::raw("       "),
                    Span::styled(
                        format!("{}{}", profile.transport.target(), pin),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
            ])
        })
        .collect();
    let filter = if state.profile_filter.is_empty() {
        String::new()
    } else {
        format!(" filter: {}", state.profile_filter)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!("Profiles ({}){filter}", profiles.len()));
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new("No profiles yet.\n\nPress n to add one.\n\nSSH: sshd + pilotd --stdio\nDirect: pilotd serve :7777 + Noise")
                .block(block)
                .wrap(Wrap { trim: false }),
            cols[0],
        );
    } else {
        let list = List::new(items)
            .block(block)
            .highlight_style(
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        let mut stateful = ratatui::widgets::ListState::default();
        stateful.select(Some(
            state.selected_profile.min(profiles.len().saturating_sub(1)),
        ));
        frame.render_stateful_widget(list, cols[0], &mut stateful);
    }

    let mut lines = Vec::new();
    if let Some(profile) = state.selected_profile() {
        lines.push(Line::from(Span::styled(
            profile.name.clone(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(format!(
            "transport  {}",
            profile.transport.kind()
        )));
        lines.push(Line::from(format!(
            "target     {}",
            profile.transport.target()
        )));
        lines.push(Line::from(format!(
            "encryption {}",
            profile.transport.encryption()
        )));
        match &profile.transport {
            pilot_proto::config::Transport::Ssh {
                port,
                user,
                identity,
                remote_command,
                ssh_options,
                ..
            } => {
                lines.push(Line::from(format!(
                    "ssh port   {}",
                    port.map(|p| p.to_string()).unwrap_or_else(|| "22".into())
                )));
                lines.push(Line::from(format!(
                    "ssh user   {}",
                    user.clone().unwrap_or_else(|| "(from ssh config)".into())
                )));
                lines.push(Line::from(format!(
                    "ssh key    {}",
                    identity
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "(ssh agent/config)".into())
                )));
                lines.push(Line::from(format!(
                    "command    {}",
                    remote_command
                        .clone()
                        .unwrap_or_else(|| "pilotd --stdio".into())
                )));
                if !ssh_options.is_empty() {
                    lines.push(Line::from(format!("ssh opts   {}", ssh_options.join(" "))));
                }
            }
            pilot_proto::config::Transport::Direct {
                server_public_key, ..
            } => {
                let pin = server_public_key
                    .as_ref()
                    .and_then(|key| {
                        pilot_proto::identity::decode_public_key(key)
                            .ok()
                            .map(|raw| pilot_proto::identity::fingerprint(&raw))
                    })
                    .unwrap_or_else(|| "(not pinned — TOFU on first connect)".into());
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "pinned server key",
                    Style::default().fg(Color::DarkGray),
                )));
                lines.push(Line::from(pin));
            }
        }
        if let Some(welcome) = &state.welcome {
            if state.connection.profile() == Some(profile.name.as_str()) {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "server",
                    Style::default().fg(Color::DarkGray),
                )));
                lines.push(Line::from(format!(
                    "{} {} · {}",
                    welcome.server_version, welcome.hostname, welcome.os
                )));
                lines.push(Line::from(format!(
                    "caps: {}",
                    welcome.capabilities.join(", ")
                )));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "enter connect · t test · e edit · d delete",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        lines.push(Line::from("Select or create a profile."));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(Borders::ALL).title("Details"))
            .wrap(Wrap { trim: false }),
        cols[1],
    );
}

fn draw_dashboard(state: &State, frame: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(46),
            Constraint::Percentage(34),
            Constraint::Percentage(20),
        ])
        .split(area);

    let top = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(rows[0]);

    let mut system = Vec::new();
    if let Some(info) = &state.sysinfo {
        system.push(Line::from(format!("host      {}", info.hostname)));
        system.push(Line::from(format!("os        {} ({})", info.os, info.arch)));
        system.push(Line::from(format!("kernel    {}", info.kernel)));
        system.push(Line::from(format!(
            "uptime    {}",
            format_duration(info.uptime_secs)
        )));
        system.push(Line::from(format!(
            "load      {:.2} {:.2} {:.2}",
            info.load_avg[0], info.load_avg[1], info.load_avg[2]
        )));
        system.push(Line::from(format!("cpus      {}", info.cpu_count)));
        system.push(Line::from(format!(
            "memory    {} / {} MiB available",
            info.memory_available_kb / 1024,
            info.memory_total_kb / 1024
        )));
    } else {
        system.push(Line::from("No SysInfo yet."));
        system.push(Line::from(""));
        system.push(Line::from("Connect a profile and press r."));
    }
    frame.render_widget(
        Paragraph::new(system)
            .block(Block::default().borders(Borders::ALL).title("System"))
            .wrap(Wrap { trim: false }),
        top[0],
    );

    let mut caps = Vec::new();
    match &state.connection {
        ConnectionState::Connected {
            profile,
            transport,
            encryption,
        } => {
            caps.push(Line::from(vec![
                Span::styled("profile  ", Style::default().fg(Color::DarkGray)),
                Span::raw(profile.clone()),
            ]));
            caps.push(Line::from(vec![
                Span::styled("transport ", Style::default().fg(Color::DarkGray)),
                Span::raw(transport.clone()),
            ]));
            caps.push(Line::from(vec![
                Span::styled("encrypted ", Style::default().fg(Color::DarkGray)),
                Span::styled(encryption.clone(), Style::default().fg(Color::Green)),
            ]));
        }
        _ => caps.push(Line::from("not connected")),
    }
    if let Some(welcome) = &state.welcome {
        caps.push(Line::from(""));
        caps.push(Line::from(Span::styled(
            "capabilities",
            Style::default().fg(Color::DarkGray),
        )));
        for cap in &welcome.capabilities {
            caps.push(Line::from(format!("• {cap}")));
        }
    }
    frame.render_widget(
        Paragraph::new(caps)
            .block(Block::default().borders(Borders::ALL).title("Session"))
            .wrap(Wrap { trim: false }),
        top[1],
    );

    let disks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[1]);
    if let Some(info) = &state.sysinfo {
        if info.disks.is_empty() {
            frame.render_widget(
                Paragraph::new("No disk information").block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Filesystem usage"),
                ),
                rows[1],
            );
        } else {
            for (i, disk) in info.disks.iter().take(2).enumerate() {
                let ratio = if disk.total_bytes == 0 {
                    0.0
                } else {
                    (disk.total_bytes - disk.available_bytes) as f64 / disk.total_bytes as f64
                };
                let gauge = Gauge::default()
                    .block(Block::default().borders(Borders::ALL).title(format!(
                        "{} ({} GiB free)",
                        disk.path,
                        disk.available_bytes / (1024 * 1024 * 1024)
                    )))
                    .gauge_style(Style::default().fg(if disk.used_percent > 90 {
                        Color::Red
                    } else {
                        Color::Cyan
                    }))
                    .ratio(ratio.clamp(0.0, 1.0));
                frame.render_widget(gauge, disks[i]);
            }
        }
    } else {
        frame.render_widget(
            Paragraph::new("—").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Filesystem usage"),
            ),
            rows[1],
        );
    }

    let shortcuts = vec![
        Line::from("3 shell   4 files   5 processes   6 services   7 logs"),
        Line::from("r refresh sysinfo   x disconnect   / palette   ? help"),
        Line::from(format!(
            "last error: {}",
            state.last_error.clone().unwrap_or_else(|| "none".into())
        )),
    ];
    frame.render_widget(
        Paragraph::new(shortcuts)
            .block(Block::default().borders(Borders::ALL).title("Shortcuts"))
            .wrap(Wrap { trim: false }),
        rows[2],
    );
}

fn draw_shell(state: &State, frame: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(3)])
        .split(area);
    let visible = rows[0].height.saturating_sub(2) as usize;
    let lines: Vec<Line> = state
        .shell
        .lines
        .iter()
        .map(|line| {
            let style = match line.kind {
                OutputKind::Stdout => Style::default(),
                OutputKind::Stderr => Style::default().fg(Color::Red),
                OutputKind::Info => Style::default().fg(Color::DarkGray),
            };
            Line::from(Span::styled(line.text.clone(), style))
        })
        .collect();
    let end = lines
        .len()
        .saturating_sub(state.shell.scroll.min(lines.len()));
    let start = end.saturating_sub(visible);
    let shown: Vec<Line> = if lines.is_empty() {
        vec![
            Line::from("Shell runs /bin/sh -c on the server."),
            Line::from("Type a command and press enter. Ctrl-C cancels the process group."),
            Line::from("Up/Down recalls history; Ctrl-L clears the scrollback."),
        ]
    } else {
        lines[start..end].to_vec()
    };
    let running = if state.shell.running {
        " · running"
    } else {
        ""
    };
    frame.render_widget(
        Paragraph::new(shown)
            .block(Block::default().borders(Borders::ALL).title(format!(
                "Shell · {}{running}",
                state.connection.profile().unwrap_or("not connected")
            )))
            .wrap(Wrap { trim: false }),
        rows[0],
    );
    let input_block = Block::default().borders(Borders::ALL).title("Command");
    let inner = input_block.inner(rows[1]);
    frame.render_widget(input_block, rows[1]);
    let prompt = format!("$ {}", state.shell.input);
    frame.render_widget(Paragraph::new(prompt.clone()), inner);
    frame.set_cursor_position((
        inner.x + 2 + state.shell.input.chars().count() as u16,
        inner.y,
    ));
}

fn draw_files(state: &State, frame: &mut Frame, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);
    let filter = if state.files.filter.is_empty() {
        String::new()
    } else {
        format!(" /{}", state.files.filter)
    };
    let hidden = if state.files.show_hidden {
        " hidden"
    } else {
        ""
    };
    let block = Block::default().borders(Borders::ALL).title(format!(
        "{}  [{}]{filter}{hidden}",
        state.files.cwd,
        state.files.sort.label()
    ));
    let entries = state.files.filtered_entries();
    let rows: Vec<Row> = entries
        .iter()
        .map(|entry| {
            let icon = match entry.kind.as_str() {
                "dir" => "/",
                "symlink" => "@",
                _ => "",
            };
            let style = if entry.kind == "dir" {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(format!("{}{}", entry.name, icon)),
                Cell::from(human_size(entry.size)),
                Cell::from(format_mode(entry.mode)),
                Cell::from(format_time(entry.mtime)),
            ])
            .style(style)
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Min(18),
            Constraint::Length(9),
            Constraint::Length(9),
            Constraint::Length(16),
        ],
    )
    .header(
        Row::new(vec!["name", "size", "mode", "modified"]).style(
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(block)
    .row_highlight_style(Style::default().bg(Color::DarkGray))
    .highlight_symbol("▶ ");
    let mut table_state = TableState::default();
    table_state.select(Some(
        state.files.selected.min(entries.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(table, cols[0], &mut table_state);

    match state.files.mode {
        FileMode::Browse => {
            let mut lines = Vec::new();
            if let Some(entry) = state.files.selected_entry() {
                lines.push(Line::from(Span::styled(
                    entry.path.clone(),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(""));
                lines.push(Line::from(format!("kind   {}", entry.kind)));
                lines.push(Line::from(format!("size   {} bytes", entry.size)));
                lines.push(Line::from(format!("mode   {}", format_mode(entry.mode))));
                lines.push(Line::from(format!("mtime  {}", format_time(entry.mtime))));
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "enter open · v view · e edit",
                    Style::default().fg(Color::DarkGray),
                )));
                lines.push(Line::from(Span::styled(
                    "g download · u upload · R rename · d delete",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                lines.push(Line::from("Empty directory."));
            }
            if !state.files.message.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(state.files.message.clone()));
            }
            frame.render_widget(
                Paragraph::new(lines)
                    .block(Block::default().borders(Borders::ALL).title("Details"))
                    .wrap(Wrap { trim: false }),
                cols[1],
            );
        }
        FileMode::View => {
            if let Some(view) = &state.files.view {
                let kind = if view.binary { "binary hex" } else { "text" };
                let text: Vec<&str> = view.text.lines().collect();
                let visible = cols[1].height.saturating_sub(2) as usize;
                let start = view.scroll.min(text.len());
                let end = (start + visible).min(text.len());
                let body = Paragraph::new(text[start..end].join("\n"))
                    .block(Block::default().borders(Borders::ALL).title(format!(
                        "View · {} · {} · {} bytes{}",
                        view.path,
                        kind,
                        view.size,
                        if view.truncated {
                            " · truncated at 8 MiB"
                        } else {
                            ""
                        }
                    )))
                    .wrap(Wrap { trim: false });
                frame.render_widget(body, cols[1]);
            }
        }
        FileMode::Edit => {
            if let Some(editor) = &state.files.editor {
                let visible = cols[1].height.saturating_sub(2) as usize;
                let start = editor.row.saturating_sub(visible.saturating_sub(1) / 2);
                let end = (start + visible).min(editor.lines.len());
                let lines: Vec<Line> = (start..end)
                    .map(|i| {
                        let style = if i == editor.row {
                            Style::default().bg(Color::DarkGray)
                        } else {
                            Style::default()
                        };
                        Line::from(Span::styled(
                            format!(
                                "{:>4} {}",
                                i + 1,
                                editor.lines.get(i).cloned().unwrap_or_default()
                            ),
                            style,
                        ))
                    })
                    .collect();
                let title = format!(
                    "Edit · {}{}",
                    editor.path,
                    if editor.dirty { " •" } else { "" }
                );
                frame.render_widget(
                    Paragraph::new(lines)
                        .block(Block::default().borders(Borders::ALL).title(title)),
                    cols[1],
                );
                let row = (editor.row.saturating_sub(start)) as u16;
                let col = editor.col as u16 + 5;
                let inner = Block::default().borders(Borders::ALL).inner(cols[1]);
                frame.set_cursor_position((inner.x + col, inner.y + row));
            }
        }
    }
}

fn draw_processes(state: &State, frame: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(4)])
        .split(area);
    let entries = state.procs.filtered();
    let table_rows: Vec<Row> = entries
        .iter()
        .map(|proc| {
            let style = match proc.state.as_str() {
                "running" => Style::default().fg(Color::Green),
                "zombie" => Style::default().fg(Color::Red),
                _ => Style::default(),
            };
            Row::new(vec![
                Cell::from(proc.pid.to_string()),
                Cell::from(proc.ppid.to_string()),
                Cell::from(proc.user.clone()),
                Cell::from(proc.state.clone()),
                Cell::from(format!("{:.1}", proc.cpu_percent)),
                Cell::from(human_size(proc.rss_bytes)),
                Cell::from(truncate(&proc.command, 48)),
            ])
            .style(style)
        })
        .collect();
    let filter = if state.procs.filter.is_empty() {
        String::new()
    } else {
        format!(" /{}", state.procs.filter)
    };
    let table = Table::new(
        table_rows,
        [
            Constraint::Length(7),
            Constraint::Length(7),
            Constraint::Length(10),
            Constraint::Length(11),
            Constraint::Length(6),
            Constraint::Length(8),
            Constraint::Min(20),
        ],
    )
    .header(
        Row::new(vec![
            "pid", "ppid", "user", "state", "cpu%", "rss", "command",
        ])
        .style(
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(Block::default().borders(Borders::ALL).title(format!(
        "Processes ({}) sort {} {filter}",
        entries.len(),
        state.procs.sort.label()
    )))
    .row_highlight_style(Style::default().bg(Color::DarkGray))
    .highlight_symbol("▶ ");
    let mut table_state = TableState::default();
    table_state.select(Some(
        state.procs.selected.min(entries.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(table, rows[0], &mut table_state);

    let details = state
        .procs
        .selected_entry()
        .map(|p| {
            format!(
                "pid {} · ppid {} · user {} · state {} · cpu {:.1}% · rss {}\n{}",
                p.pid,
                p.ppid,
                p.user,
                p.state,
                p.cpu_percent,
                human_size(p.rss_bytes),
                p.command
            )
        })
        .unwrap_or_else(|| "No process selected.".into());
    frame.render_widget(
        Paragraph::new(details)
            .block(Block::default().borders(Borders::ALL).title("Selected"))
            .wrap(Wrap { trim: false }),
        rows[1],
    );
}

fn draw_services(state: &State, frame: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(5)])
        .split(area);
    let units = state.services.filtered();
    let table_rows: Vec<Row> = units
        .iter()
        .map(|unit| {
            let style = match unit.active.as_str() {
                "active" => Style::default().fg(Color::Green),
                "failed" => Style::default().fg(Color::Red),
                _ => Style::default().fg(Color::DarkGray),
            };
            Row::new(vec![
                Cell::from(unit.unit.clone()),
                Cell::from(unit.load.clone()),
                Cell::from(unit.active.clone()),
                Cell::from(unit.sub.clone()),
                Cell::from(truncate(&unit.description, 40)),
            ])
            .style(style)
        })
        .collect();
    let filter = if state.services.filter.is_empty() {
        String::new()
    } else {
        format!(" /{}", state.services.filter)
    };
    let table = Table::new(
        table_rows,
        [
            Constraint::Length(30),
            Constraint::Length(8),
            Constraint::Length(9),
            Constraint::Length(12),
            Constraint::Min(15),
        ],
    )
    .header(
        Row::new(vec!["unit", "load", "active", "sub", "description"]).style(
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!("Services ({}){filter}", units.len())),
    )
    .row_highlight_style(Style::default().bg(Color::DarkGray))
    .highlight_symbol("▶ ");
    let mut table_state = TableState::default();
    table_state.select(Some(
        state.services.selected.min(units.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(table, rows[0], &mut table_state);

    let details = state
        .services
        .details
        .clone()
        .or_else(|| {
            state
                .services
                .selected_unit()
                .map(|u| format!("{} — {}", u.unit, u.description))
        })
        .unwrap_or_else(|| {
            if state.services.units.is_empty() {
                "No units. systemd may be unavailable on this host.".into()
            } else {
                "Select a unit; d shows details.".into()
            }
        });
    frame.render_widget(
        Paragraph::new(details)
            .block(Block::default().borders(Borders::ALL).title("Details"))
            .wrap(Wrap { trim: false }),
        rows[1],
    );
}

fn draw_moduled(state: &State, frame: &mut Frame, area: Rect) {
    if !state.moduled_capable() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    "moduled is not available on this server",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from("Enable it in server.json and restart pilotd:"),
                Line::from(""),
                Line::from("  \"moduled\": {"),
                Line::from("    \"enabled\": true,"),
                Line::from("    \"binary\": \"moduled\","),
                Line::from("    \"service\": \"moduled.service\""),
                Line::from("  }"),
                Line::from(""),
                Line::from("The server advertises the `moduled` capability only when enabled."),
            ])
            .block(Block::default().borders(Borders::ALL).title("Moduled"))
            .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(7),
            Constraint::Min(5),
            Constraint::Length(8),
        ])
        .split(area);
    let status = state.moduled.status.as_ref();
    let mut header = Vec::new();
    header.push(Line::from(vec![
        Span::styled("daemon  ", Style::default().fg(Color::DarkGray)),
        match status {
            Some(status) if status.running => {
                Span::styled("running", Style::default().fg(Color::Green))
            }
            Some(_) => Span::styled("stopped", Style::default().fg(Color::Red)),
            None => Span::styled("unknown", Style::default().fg(Color::DarkGray)),
        },
    ]));
    header.push(Line::from(format!(
        "service {}",
        status
            .and_then(|status| status.service.as_deref())
            .unwrap_or("(none; lifecycle actions unsupported)")
    )));
    header.push(Line::from(format!(
        "binary  {}",
        status
            .map(|status| status.binary.as_str())
            .unwrap_or("(press r to query)")
    )));
    if let Some(status) = status {
        header.push(Line::from(format!("check   exit {}", status.check_exit)));
        header.push(Line::from(format!(
            "summary {}",
            if status.summary.is_empty() {
                "-"
            } else {
                &status.summary
            }
        )));
    }
    if !state.moduled.message.is_empty() {
        header.push(Line::from(Span::styled(
            state.moduled.message.clone(),
            Style::default().fg(Color::Cyan),
        )));
    }
    frame.render_widget(
        Paragraph::new(header)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("moduled daemon"),
            )
            .wrap(Wrap { trim: false }),
        rows[0],
    );

    let modules = state.moduled.filtered();
    let table_rows: Vec<Row> = modules
        .iter()
        .map(|module| {
            let style = if module.problem.is_some() {
                Style::default().fg(Color::Red)
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(module.name.clone()),
                Cell::from(truncate(module.next.as_deref().unwrap_or("-"), 30)),
                Cell::from(truncate(module.last.as_deref().unwrap_or("-"), 34)),
                Cell::from(truncate(module.problem.as_deref().unwrap_or(""), 30)),
            ])
            .style(style)
        })
        .collect();
    let filter = if state.moduled.filter.is_empty() {
        String::new()
    } else {
        format!(" /{}", state.moduled.filter)
    };
    let table = Table::new(
        table_rows,
        [
            Constraint::Length(26),
            Constraint::Length(32),
            Constraint::Length(36),
            Constraint::Min(16),
        ],
    )
    .header(
        Row::new(vec!["module", "next", "last", "problem"]).style(
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!("Modules ({}){filter}", modules.len())),
    )
    .row_highlight_style(Style::default().bg(Color::DarkGray))
    .highlight_symbol("▶ ");
    let mut table_state = TableState::default();
    table_state.select(Some(
        state.moduled.selected.min(modules.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(table, rows[1], &mut table_state);

    let details = state
        .moduled
        .details
        .clone()
        .or_else(|| {
            state.moduled.selected_module().map(|module| {
                format!(
                    "{}  next: {}  last: {}  problem: {}",
                    module.name,
                    module.next.as_deref().unwrap_or("-"),
                    module.last.as_deref().unwrap_or("-"),
                    module.problem.as_deref().unwrap_or("-")
                )
            })
        })
        .unwrap_or_else(|| {
            if status.is_some() {
                "Select a module and press enter for details and check-output tail.".into()
            } else {
                "Press r to query moduled --check.".into()
            }
        });
    frame.render_widget(
        Paragraph::new(details)
            .block(Block::default().borders(Borders::ALL).title("Details"))
            .wrap(Wrap { trim: false }),
        rows[2],
    );
}

fn draw_logs(state: &State, frame: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(3)])
        .split(area);
    let lines = state.logs.filtered();
    let visible = rows[0].height.saturating_sub(2) as usize;
    let end = lines
        .len()
        .saturating_sub(state.logs.scroll.min(lines.len()));
    let start = end.saturating_sub(visible);
    let body: Vec<Line> = if lines.is_empty() {
        vec![Line::from(
            "No log lines yet. Press o to pick journal unit or file path.",
        )]
    } else {
        lines[start..end]
            .iter()
            .map(|line| Line::from((*line).clone()))
            .collect()
    };
    let follow = if state.logs.follow {
        "follow"
    } else {
        "snapshot"
    };
    let active = if state.logs.active { " · live" } else { "" };
    let filter = if state.logs.filter.is_empty() {
        String::new()
    } else {
        format!(" /{}", state.logs.filter)
    };
    frame.render_widget(
        Paragraph::new(body)
            .block(Block::default().borders(Borders::ALL).title(format!(
                "Logs · {} · {follow}{active}{filter}",
                state.logs.source_label()
            )))
            .wrap(Wrap { trim: false }),
        rows[0],
    );
    let info = format!(
        "{} lines buffered · o source · r reopen · f follow · c clear · w save · esc close",
        state.logs.lines.len()
    );
    frame.render_widget(
        Paragraph::new(info).block(Block::default().borders(Borders::ALL).title("Info")),
        rows[1],
    );
}

fn draw_help(_state: &State, frame: &mut Frame, area: Rect) {
    frame.render_widget(help_widget(), area);
}

fn help_widget() -> Paragraph<'static> {
    let lines = vec![
        Line::from(Span::styled(
            "Global",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  1-9 screens, m/0 moduled   tab / shift-tab next/prev screen"),
        Line::from("  ? help overlay   : command palette   q back/quit   esc back"),
        Line::from("  ctrl-c quit (or cancel a running shell command)"),
        Line::from(""),
        Line::from(Span::styled(
            "Connections",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  enter/c connect   t test   n new   e edit   d delete"),
        Line::from("  / filter profiles   x disconnect"),
        Line::from(""),
        Line::from(Span::styled(
            "Shell",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  enter run   ctrl-c cancel   ctrl-l clear"),
        Line::from("  ↑/↓ history   PgUp/PgDn scroll   home/end top/bottom"),
        Line::from(""),
        Line::from(Span::styled(
            "Files",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  enter open/view   e edit   ctrl-s save   esc back"),
        Line::from("  h hidden   s sort   / filter   n mkdir   R rename   d delete"),
        Line::from("  g download   u upload"),
        Line::from(""),
        Line::from(Span::styled(
            "Processes",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  r refresh   s sort   / filter   enter details"),
        Line::from("  k SIGTERM   K SIGKILL   i SIGINT (confirmation required)"),
        Line::from(""),
        Line::from(Span::styled(
            "Services",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  r refresh   s start   S stop   R restart   d details   / filter"),
        Line::from(""),
        Line::from(Span::styled(
            "Moduled",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  m or 0 open   r refresh   s start   x stop   R restart"),
        Line::from("  l journal logs for the service   enter module details   / filter"),
        Line::from(""),
        Line::from(Span::styled(
            "Logs",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  o open source   r reopen   f follow   / filter"),
        Line::from("  c clear   w save to local file   esc close   PgUp/PgDn scroll"),
        Line::from(""),
        Line::from(Span::styled(
            "Palette commands",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  :connect [name]  :disconnect  :refresh  :screen <1-9|name>"),
        Line::from("  :files :shell :processes :services :logs :dashboard :settings :quit"),
    ];
    Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title("Keybindings"))
        .wrap(Wrap { trim: false })
}

fn draw_settings(state: &State, frame: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(9),
            Constraint::Min(5),
            Constraint::Length(5),
        ])
        .split(area);
    let info = vec![
        Line::from(format!("config        {}", state.config_path)),
        Line::from(format!("client key    {}", state.identity_fingerprint)),
        Line::from(format!(
            "server        {}",
            state
                .connection
                .profile()
                .map(|p| p.to_string())
                .unwrap_or_else(|| "not connected".into())
        )),
        Line::from("crypto        Noise XX · X25519 · ChaChaPoly · BLAKE2s (direct)"),
        Line::from("              OpenSSH channel (ssh transport)"),
        Line::from(format!("profiles      {}", state.profiles.len())),
        Line::from("pilot · encrypted client/server administration"),
    ];
    frame.render_widget(
        Paragraph::new(info)
            .block(Block::default().borders(Borders::ALL).title("About"))
            .wrap(Wrap { trim: false }),
        rows[0],
    );

    let pins = state.pinned_keys();
    let table_rows: Vec<Row> = pins
        .iter()
        .map(|(name, fingerprint, _)| {
            Row::new(vec![
                Cell::from(name.clone()),
                Cell::from(fingerprint.clone()),
            ])
        })
        .collect();
    let table = Table::new(table_rows, [Constraint::Length(20), Constraint::Min(50)])
        .header(
            Row::new(vec!["profile", "pinned server key (SHA-256)"]).style(
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
        )
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Server keys (TOFU pins)"),
        )
        .row_highlight_style(Style::default().bg(Color::DarkGray))
        .highlight_symbol("▶ ");
    let mut table_state = TableState::default();
    table_state.select(Some(
        state.settings.selected.min(pins.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(table, rows[1], &mut table_state);

    frame.render_widget(
        Paragraph::new("x clear selected pin · the next direct connection will ask again")
            .block(Block::default().borders(Borders::ALL).title("Pins")),
        rows[2],
    );
}

fn draw_modal(modal: &Modal, frame: &mut Frame, area: Rect) {
    match modal {
        Modal::Confirm {
            title,
            message,
            action,
        } => {
            let popup = centered_rect(60, 30, area);
            frame.render_widget(Clear, popup);
            let hint = match action {
                crate::tui::app::ConfirmAction::DeleteFile { .. } => "This cannot be undone.",
                crate::tui::app::ConfirmAction::KillProcess { .. } => {
                    "The process will receive the signal immediately."
                }
                _ => "",
            };
            let text = vec![
                Line::from(message.clone()),
                Line::from(""),
                Line::from(Span::styled(hint, Style::default().fg(Color::Red))),
                Line::from(""),
                Line::from(Span::styled(
                    "y / enter confirm      n / esc cancel",
                    Style::default().fg(Color::DarkGray),
                )),
            ];
            frame.render_widget(
                Paragraph::new(text)
                    .block(Block::default().borders(Borders::ALL).title(title.clone()))
                    .wrap(Wrap { trim: false }),
                popup,
            );
        }
        Modal::Input {
            title,
            prompt,
            value,
            ..
        } => {
            let popup = centered_rect(70, 25, area);
            frame.render_widget(Clear, popup);
            let text = vec![
                Line::from(prompt.clone()),
                Line::from(""),
                Line::from(format!("{value}_")),
                Line::from(""),
                Line::from(Span::styled(
                    "enter accept      esc cancel",
                    Style::default().fg(Color::DarkGray),
                )),
            ];
            frame.render_widget(
                Paragraph::new(text)
                    .block(Block::default().borders(Borders::ALL).title(title.clone()))
                    .wrap(Wrap { trim: false }),
                popup,
            );
        }
        Modal::Error { message } => {
            let popup = centered_rect(70, 35, area);
            frame.render_widget(Clear, popup);
            let text = vec![
                Line::from(Span::styled(
                    "Error",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(message.clone()),
                Line::from(""),
                Line::from(Span::styled(
                    "press any key to dismiss",
                    Style::default().fg(Color::DarkGray),
                )),
            ];
            frame.render_widget(
                Paragraph::new(text)
                    .block(Block::default().borders(Borders::ALL).title("pilot"))
                    .wrap(Wrap { trim: false }),
                popup,
            );
        }
        Modal::Tofu {
            profile,
            fingerprint,
            sas,
            ..
        } => {
            let popup = centered_rect(76, 42, area);
            frame.render_widget(Clear, popup);
            let text = vec![
                Line::from(Span::styled(
                    "First connection — verify the server key",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(format!(
                    "Profile {} has no pinned key. The server presented:",
                    profile.name
                )),
                Line::from(""),
                Line::from(Span::styled(
                    fingerprint.clone(),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled("SAS: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        sas.clone(),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(""),
                Line::from("Compare the fingerprint and SAS with the server operator"),
                Line::from("(the server logs the same SAS for this handshake)."),
                Line::from("A mismatch means a man-in-the-middle: press n."),
                Line::from(""),
                Line::from(Span::styled(
                    "y / enter trust and pin      n / esc refuse",
                    Style::default().fg(Color::DarkGray),
                )),
            ];
            frame.render_widget(
                Paragraph::new(text)
                    .block(Block::default().borders(Borders::ALL).title("TOFU"))
                    .wrap(Wrap { trim: false }),
                popup,
            );
        }
        Modal::ProfileForm(form) => {
            let popup = centered_rect(76, 70, area);
            frame.render_widget(Clear, popup);
            let block = Block::default()
                .borders(Borders::ALL)
                .title(form.title.clone());
            let inner = block.inner(popup);
            frame.render_widget(block, popup);
            let mut lines = Vec::new();
            for field in form.visible_fields() {
                let focused = form.focus == field;
                let value = match field {
                    0 => form.name.clone(),
                    1 => form.transport.label().to_string(),
                    2 => form.host.clone(),
                    3 => form.port.clone(),
                    4 => form.user.clone(),
                    5 => form.ssh_identity.clone(),
                    6 => form.remote_command.clone(),
                    _ => form.server_key.clone(),
                };
                let show = match field {
                    5 | 7 => mask(&value),
                    _ => value,
                };
                let style = if focused {
                    Style::default()
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        "{:<18} {}",
                        crate::tui::app::ProfileForm::field_label(field),
                        show
                    ),
                    style,
                )));
            }
            lines.push(Line::from(""));
            if !form.error.is_empty() {
                lines.push(Line::from(Span::styled(
                    form.error.clone(),
                    Style::default().fg(Color::Red),
                )));
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                "tab/↑↓ field   ←→/space toggle transport",
                Style::default().fg(Color::DarkGray),
            )));
            lines.push(Line::from(Span::styled(
                "enter save   esc cancel",
                Style::default().fg(Color::DarkGray),
            )));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        }
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn format_mode(mode: u32) -> String {
    if mode == 0 {
        return "-".into();
    }
    format!("{:o}", mode & 0o7777)
}

fn format_time(mtime: i64) -> String {
    if mtime <= 0 {
        return "-".into();
    }
    chrono::DateTime::from_timestamp(mtime, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| mtime.to_string())
}

fn format_duration(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3600;
    let minutes = (secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn short_fingerprint(value: &str) -> String {
    value.chars().take(19).collect()
}

fn mask(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 12 {
        "•".repeat(chars.len())
    } else {
        let head: String = chars.iter().take(6).collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    }
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;
    use crate::tui::app::{ActiveStream, ConfirmAction, InputAction, ProfileForm, State};

    fn base_state() -> State {
        State::new(
            vec![],
            "/tmp/client.json".into(),
            "AA:BB:CC:DD".into(),
            None,
            None,
        )
    }

    fn render(state: &State) {
        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| view(state, frame)).unwrap();
        let buffer = terminal.backend().buffer();
        assert!(!buffer.content.is_empty());
    }

    #[test]
    fn renders_every_screen() {
        let mut state = base_state();
        for screen in Screen::ALL {
            state.screen = screen;
            render(&state);
        }
    }

    #[test]
    fn renders_modals() {
        let mut state = base_state();
        for modal in [
            Modal::Confirm {
                title: "Delete".into(),
                message: "sure?".into(),
                action: ConfirmAction::DeleteProfile("x".into()),
            },
            Modal::Input {
                title: "Input".into(),
                prompt: "value".into(),
                value: "abc".into(),
                action: InputAction::SetFilter(Screen::Files),
            },
            Modal::Error {
                message: "boom".into(),
            },
            Modal::Tofu {
                profile: pilot_proto::config::Profile::new(
                    "box",
                    pilot_proto::config::Transport::Direct {
                        host: "h".into(),
                        port: 7777,
                        server_public_key: None,
                    },
                ),
                server_key: "AAAA".into(),
                fingerprint: "AA:BB".into(),
                sas: "001 002 003 004 005 006".into(),
            },
            Modal::ProfileForm(ProfileForm::new()),
        ] {
            state.modal = Some(modal);
            render(&state);
        }
    }

    #[test]
    fn renders_palette_and_help_overlay() {
        let mut state = base_state();
        state.palette = Some("files".into());
        state.show_help_overlay = true;
        render(&state);
    }

    #[test]
    fn renders_tiny_terminal_without_panic() {
        let state = base_state();
        let backend = TestBackend::new(20, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| view(&state, frame)).unwrap();
    }

    #[test]
    fn renders_populated_screens() {
        let mut state = base_state();
        state.profiles = vec![pilot_proto::config::Profile::new(
            "box",
            pilot_proto::config::Transport::Direct {
                host: "10.0.0.1".into(),
                port: 7777,
                server_public_key: None,
            },
        )];
        state.welcome = Some(pilot_proto::Welcome {
            server_version: "0.1.0".into(),
            hostname: "h".into(),
            os: "linux".into(),
            capabilities: vec!["exec".into(), "files".into(), "moduled".into()],
            server_public_key: None,
        });
        state.sysinfo = Some(pilot_proto::message::SysInfo {
            hostname: "h".into(),
            os: "Linux".into(),
            arch: "x86_64".into(),
            kernel: "6.0".into(),
            uptime_secs: 12345,
            load_avg: [0.1, 0.2, 0.3],
            cpu_count: 8,
            memory_total_kb: 1024,
            memory_available_kb: 512,
            disks: vec![pilot_proto::message::DiskUsage {
                path: "/".into(),
                total_bytes: 100,
                available_bytes: 50,
                used_percent: 50,
            }],
        });
        state.shell.lines.push(crate::tui::app::ShellLine {
            text: "hello".into(),
            kind: OutputKind::Stdout,
        });
        state.files.entries.push(pilot_proto::message::FsEntry {
            name: "file.txt".into(),
            path: "/file.txt".into(),
            kind: "file".into(),
            size: 12,
            mtime: 1,
            mode: 0o644,
        });
        state.procs.entries.push(pilot_proto::message::ProcEntry {
            pid: 1,
            ppid: 0,
            user: "root".into(),
            state: "running".into(),
            cpu_percent: 0.0,
            rss_bytes: 1024,
            command: "init".into(),
        });
        state
            .services
            .units
            .push(pilot_proto::message::ServiceUnit {
                unit: "ssh.service".into(),
                load: "loaded".into(),
                active: "active".into(),
                sub: "running".into(),
                description: "OpenSSH".into(),
            });
        state.moduled.status = Some(pilot_proto::message::ModuledStatusResult {
            running: true,
            service: Some("moduled.service".into()),
            binary: "moduled".into(),
            check_exit: 0,
            check_output: "alpha: next soon".into(),
            modules: vec![pilot_proto::message::ModuledModule {
                name: "alpha".into(),
                next: Some("soon".into()),
                last: Some("yesterday ok".into()),
                problem: None,
            }],
            summary: "1 modules, 0 with problems".into(),
        });
        state.logs.lines.push("a log line".into());
        state.logs.active = true;
        state.active_stream = Some(ActiveStream::Logs);
        for screen in Screen::ALL {
            state.screen = screen;
            render(&state);
        }
        for mode in [FileMode::View, FileMode::Edit] {
            state.screen = Screen::Files;
            state.files.mode = mode;
            state.files.view = Some(crate::tui::app::FileView {
                path: "/file.txt".into(),
                text: "hello\nworld".into(),
                binary: false,
                size: 11,
                truncated: false,
                scroll: 0,
            });
            state.files.editor = Some(crate::tui::app::Editor::from_text(
                "/file.txt",
                "hello\nworld",
            ));
            render(&state);
        }
    }
}
