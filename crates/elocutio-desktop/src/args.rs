use clap::Parser;

#[derive(Parser, Debug, Clone, Default)]
pub struct Args {
    /// Launched automatically at user login; keep the main window hidden in the tray.
    #[arg(long, default_value_t = false)]
    pub autostart: bool,
}

impl Args {
    /// Returns whether `--autostart` is set and the main window should stay hidden on startup.
    #[cfg(any(target_os = "windows", test))]
    pub fn should_start_hidden(&self) -> bool {
        self.autostart
    }
}

#[cfg(test)]
mod tests {
    use super::Args;
    use clap::Parser;

    #[test]
    fn parses_autostart_flag() {
        let manual = Args::try_parse_from(["elocutio"]).expect("empty args parse");
        assert!(!manual.autostart);
        assert!(!manual.should_start_hidden());

        let auto = Args::try_parse_from(["elocutio", "--autostart"]).expect("autostart arg parses");
        assert!(auto.autostart);
        assert!(auto.should_start_hidden());
    }
}
