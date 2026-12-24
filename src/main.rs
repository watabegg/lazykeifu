//! lazykeifu: a TUI tool that shows Git commit graphs

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use crossterm::event::Event;

use lazykeifu::{
    app::App,
    debug_server,
    event::{self, EventReader, InputEvent},
    git::configure_git_extensions,
    keybindings::map_key_to_action,
    logging, mouse, tui, ui,
};

const MAINTENANCE_IDLE_PERIOD: Duration = Duration::from_millis(250);

#[derive(Parser)]
#[command(name = "lzkf")]
#[command(
    version,
    about = "A graph-first Git TUI with lazygit-inspired workflows"
)]
struct Cli {
    /// UI language (overrides ui.language): auto, en, ja, ko, nl, pl, pt, ru, zh-CN, zh-TW
    #[arg(long, value_name = "LANGUAGE")]
    language: Option<String>,

    /// Append debug logs and a perf summary on exit to this file
    /// (level via LAZYKEIFU_LOG, default "debug")
    #[arg(long, value_name = "PATH")]
    log_file: Option<PathBuf>,

    /// Listen for debug commands on loopback only (e.g. 127.0.0.1:7167)
    #[arg(long, value_name = "ADDR")]
    debug_listen: Option<String>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = lazykeifu::config::Config::load()?;
    lazykeifu::i18n::init(cli.language.as_deref().unwrap_or(&config.ui.language))?;

    if let Some(path) = &cli.log_file {
        logging::init(path)?;
    }
    let debug_rx = match &cli.debug_listen {
        Some(addr) => Some(debug_server::spawn(addr)?),
        None => None,
    };

    // Restore the terminal on panic
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let _ = tui::restore();
        original_hook(panic_info);
    }));

    configure_git_extensions()?;

    // Load syntax highlighting in the background so the first file open is fast
    std::thread::spawn(ui::file_diff_view::prewarm);

    // Catch terminal interrupts in the parent; exec resets these caught handlers
    // in the editor/Git child, which remains free to handle Ctrl-C itself.
    #[cfg(unix)]
    let interrupted = {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        signal_hook::flag::register(signal_hook::consts::SIGINT, flag.clone())?;
        signal_hook::flag::register(signal_hook::consts::SIGQUIT, flag.clone())?;
        flag
    };

    // Initialize application
    let mut app = App::new()?;

    // Initialize terminal
    let mut terminal = tui::init()?;
    let mut event_reader = match EventReader::new() {
        Ok(reader) => reader,
        Err(error) => {
            let _ = tui::restore();
            return Err(error);
        }
    };
    let mut last_user_input = Instant::now();

    let mut last_draw = Instant::now();
    let mut redraw = true;
    let mut message_visible = false;
    // Main loop
    loop {
        #[cfg(unix)]
        if interrupted.swap(false, std::sync::atomic::Ordering::SeqCst) {
            app.should_quit = true;
        }
        // Keep relative timestamps current even when the repository is idle.
        redraw |= app.take_redraw() || message_visible != app.get_message().is_some();
        if redraw || last_draw.elapsed() >= Duration::from_secs(30) {
            redraw = false;
            message_visible = app.get_message().is_some();
            last_draw = Instant::now();
            let draw_started = std::time::Instant::now();
            terminal.draw(|frame| {
                ui::draw(frame, &mut app);
            })?;
            app.perf.record("draw", draw_started.elapsed());
        }

        // Exit check
        if app.should_quit {
            break;
        }

        // Process all queued events before the next render
        let poll_timeout = if app.has_pending_diff() {
            event::BUSY_POLL_TIMEOUT
        } else {
            event::IDLE_POLL_TIMEOUT
        };
        let batch = event_reader.poll_events(poll_timeout)?;
        if batch.had_input() {
            last_user_input = Instant::now();
        }
        let raw_count = batch.raw_count();
        let retained_count = batch.retained_count();
        let events = batch.into_events();
        if raw_count > 0 || retained_count > 0 {
            tracing::trace!(raw_count, retained_count, "input batch normalized");
        }
        if !events.is_empty() {
            redraw = true;
            let events_started = std::time::Instant::now();
            for event in events {
                match event {
                    InputEvent::Terminal(Event::Key(key)) => {
                        tracing::debug!(?key, "terminal key");
                        if let Some(action) = map_key_to_action(key, &app) {
                            if let Err(e) = app.handle_action(action) {
                                // Show errors in the UI
                                app.show_error(format!("{}", e));
                            }
                        }
                    }
                    InputEvent::Terminal(Event::Paste(text)) => {
                        if let Err(e) = app.handle_action(lazykeifu::action::Action::Paste(text)) {
                            app.show_error(e.to_string());
                        }
                    }
                    InputEvent::Terminal(Event::Mouse(mouse_event)) => {
                        mouse::handle_mouse(&mut app, mouse_event);
                    }
                    InputEvent::Scroll {
                        mouse: mouse_event,
                        steps,
                    } => mouse::handle_scroll(&mut app, mouse_event, steps),
                    // Resize events trigger redraw automatically
                    _ => {}
                }
                if app.should_quit {
                    break;
                }
            }
            app.perf.record("events", events_started.elapsed());
        }

        // Process pending debug commands
        if let Some(rx) = &debug_rx {
            while let Ok(command) = rx.try_recv() {
                redraw = true;
                let size = terminal.size()?;
                let response = debug_server::handle_request(
                    &mut app,
                    size.width,
                    size.height,
                    command.request,
                );
                let _ = command.reply.send(response);
            }
        }

        if let Some(request) = app.workspace.external.take() {
            redraw = true;
            // Prepare before surrendering the terminal so validation errors remain in the TUI.
            match request.command(&app.repo.repo) {
                Err(error) => {
                    let _ = app.refresh(true);
                    app.show_error(error.to_string());
                }
                Ok(mut command) => {
                    drop(event_reader);
                    terminal.show_cursor()?;
                    tui::restore()?;
                    let result = command.status();
                    #[cfg(unix)]
                    interrupted.store(false, std::sync::atomic::Ordering::SeqCst);
                    terminal = tui::init()?;
                    terminal.clear()?;
                    event_reader = match EventReader::new() {
                        Ok(reader) => reader,
                        Err(error) => {
                            let _ = tui::restore();
                            return Err(error);
                        }
                    };
                    app.text_selection = None;
                    app.last_click = None;
                    app.workspace.commit = None;
                    app.workspace.stash_preview = None;
                    app.workspace.invalidate();
                    let refresh = app.refresh(true);
                    match result {
                        Ok(status) if status.success() => app.set_message(lazykeifu::tr!("Returned from Git / editor; files refreshed")),
                        Ok(status) => app.show_error(lazykeifu::trf!("Git / editor exited with {status}; inspect the refreshed files and operation status", status = status)),
                        Err(error) => app.show_error(lazykeifu::trf!("Could not launch Git / editor: {error}", error = error)),
                    }
                    if let Err(error) = refresh {
                        app.show_error(lazykeifu::trf!("Refresh failed: {error}", error = error));
                    }
                    last_user_input = Instant::now();
                }
            }
        }

        let busy = app.workspace.busy();
        app.workspace_tick();
        redraw |= busy != app.workspace.busy();
        app.update_diff_cache();
        let allow_repository_refresh = last_user_input.elapsed() >= MAINTENANCE_IDLE_PERIOD;
        app.update_fetch_status(allow_repository_refresh && !app.workspace.busy());
        app.update_push_status(allow_repository_refresh && !app.workspace.busy());
        // Repository refreshes are synchronous, so they must not compete with
        // an active input gesture for the UI thread.
        if allow_repository_refresh && !app.workspace.busy() {
            app.check_auto_refresh();
        }
    }

    app.perf.log_summary();

    // Restore terminal
    tui::restore()?;

    Ok(())
}
