use std::io::{self, IsTerminal};
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};

use crate::shared::observer::{RunEvent, RunObserverPort};

pub(super) struct QuietObserver;

impl RunObserverPort for QuietObserver {
    fn emit(&self, _: RunEvent<'_>) {}
}

pub(super) struct IndicatifObserver {
    spinner: Option<ProgressBar>,
    verbose: bool,
}

impl IndicatifObserver {
    pub(super) fn new(verbose: bool) -> Self {
        let spinner = if !verbose && io::stderr().is_terminal() {
            let pb = ProgressBar::new_spinner();
            let style = ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner())
                .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "]);
            pb.set_style(style);
            pb.enable_steady_tick(Duration::from_millis(80));
            Some(pb)
        } else {
            None
        };
        Self { spinner, verbose }
    }

    fn clear(&self) {
        if let Some(pb) = &self.spinner {
            pb.finish_and_clear();
        }
    }
}

impl RunObserverPort for IndicatifObserver {
    fn emit(&self, event: RunEvent<'_>) {
        match event {
            RunEvent::Status(message) => {
                if let Some(pb) = &self.spinner {
                    pb.set_message(message.to_owned());
                } else {
                    anstream::eprintln!("[nfu] {message}");
                }
            }
            RunEvent::Verbose(message) if self.verbose => anstream::eprintln!("[nfu] {message}"),
            RunEvent::Verbose(_) => {}
            RunEvent::Clear => self.clear(),
        }
    }
}

impl Drop for IndicatifObserver {
    fn drop(&mut self) {
        self.clear();
    }
}
