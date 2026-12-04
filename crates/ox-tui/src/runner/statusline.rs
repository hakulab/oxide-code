//! Background statusline command refresher for the TUI runner.

use tokio::sync::mpsc;

use crate::app::App;
use crate::render::statusline::{StatusLineInput, StatusSegment, run_statusline_command};

pub(super) struct StatuslineRefresher {
    external_tx: mpsc::UnboundedSender<Option<String>>,
    pub(super) external_rx: mpsc::UnboundedReceiver<Option<String>>,
    last_external_input: Option<StatusLineInput>,
    pub(super) external_in_flight: bool,
    segment_tx: mpsc::UnboundedSender<(Vec<String>, Option<String>)>,
    pub(super) segment_rx: mpsc::UnboundedReceiver<(Vec<String>, Option<String>)>,
    last_segment_input: Option<StatusLineInput>,
    pub(super) segments_in_flight: usize,
}

impl StatuslineRefresher {
    pub(super) fn new() -> Self {
        let (external_tx, external_rx) = mpsc::unbounded_channel();
        let (segment_tx, segment_rx) = mpsc::unbounded_channel();
        Self {
            external_tx,
            external_rx,
            last_external_input: None,
            external_in_flight: false,
            segment_tx,
            segment_rx,
            last_segment_input: None,
            segments_in_flight: 0,
        }
    }

    pub(super) fn poll_refresh(&mut self, app: &App) {
        if let Some(command) = app.statusline().command.clone() {
            self.poll_external(app, command);
        } else {
            self.poll_segments(app);
        }
    }

    fn poll_external(&mut self, app: &App, command: Vec<String>) {
        if self.external_in_flight {
            return;
        }
        let input = app.statusline_input();
        if self.last_external_input.as_ref() == Some(&input) {
            return;
        }
        self.last_external_input = Some(input.clone());
        self.external_in_flight = true;
        let tx = self.external_tx.clone();
        tokio::task::spawn_blocking(move || {
            let output = run_statusline_command(&command, &input).ok();
            _ = tx.send(output);
        });
    }

    fn poll_segments(&mut self, app: &App) {
        if self.segments_in_flight > 0 {
            return;
        }
        let segment_commands: Vec<Vec<String>> = app
            .statusline()
            .left
            .iter()
            .chain(app.statusline().right.iter())
            .filter_map(|seg| match seg {
                StatusSegment::Command(cmd) => Some(cmd.clone()),
                _ => None,
            })
            .collect();
        if segment_commands.is_empty() {
            return;
        }
        let input = app.statusline_input();
        if self.last_segment_input.as_ref() == Some(&input) {
            return;
        }
        self.last_segment_input = Some(input.clone());
        for cmd in segment_commands {
            self.segments_in_flight += 1;
            let tx = self.segment_tx.clone();
            let input = input.clone();
            tokio::task::spawn_blocking(move || {
                let output = run_statusline_command(&cmd, &input).ok();
                _ = tx.send((cmd, output));
            });
        }
    }
}
