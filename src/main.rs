//! Signal Messenger client for terminal

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use std::fs;
use std::io::Write as _;

use anyhow::{Context, anyhow};
use chrono::{DateTime, Utc};
use clap::Parser;
use crossterm::{
    event::{
        DisableMouseCapture, EnableMouseCapture, Event as CEvent, EventStream, KeyEvent,
        KeyEventKind, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use gurk::signal::{LocalPool, SignalManager};
use gurk::{app::App, config::Config};
use gurk::{backoff::Backoff, passphrase::Passphrase};
use gurk::{
    onboarding,
    storage::{SqliteStorage, Storage, sync_from_signal},
};
use gurk::{signal, ui};
use presage::libsignal_service::content::Content;
use presage::model::messages::Received;
use ratatui::{
    Terminal,
    backend::{Backend, ClearType, CrosstermBackend},
};
use tokio::{runtime, select};
use tokio_stream::StreamExt;
use tracing::{debug, error, info, warn};
use url::Url;
use uuid::Uuid;

const CONTACT_SYNC_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const CONTACT_SYNC_RETRY: Duration = Duration::from_secs(15 * 60);
const TARGET_FPS: u64 = 144;
const RECEIPT_TICK_PERIOD: u64 = 144;
const FRAME_BUDGET: Duration = Duration::from_millis(1000 / TARGET_FPS);
const SAVE_BUDGET: Duration = Duration::from_millis(1000);
const RECEIPT_BUDGET: Duration = Duration::from_millis(RECEIPT_TICK_PERIOD * 1000 / TARGET_FPS);

#[derive(Debug, Parser)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Enables logging to `gurk.log` in the current working directory according to RUST_LOG
    #[arg(short, long = "verbose")]
    verbosity: bool,
    /// Relinks the device (helpful when device was unlinked)
    #[arg(long)]
    relink: bool,
    /// Request contacts from the phone even if recently requested
    #[arg(long)]
    sync_contacts: bool,
    /// Passphrase to use for encrypting the database
    ///
    /// When omitted, passphrase is read from the config file, passphrase_command, and if missing, prompted for.
    #[arg(long, short, conflicts_with = "passphrase_command")]
    passphrase: Option<Passphrase>,
    /// Get a passphrase from external command. For example `pass`(password-store)
    ///
    /// When omitted, passphrase_command is read from the env "GURK_PASSPHRASE_COMMAND".
    #[arg(long, conflicts_with = "passphrase")]
    passphrase_command: Option<String>,
    /// Path to config file (overrides default config search paths)
    ///
    /// Can also be set via GURK_CONFIG environment variable.
    #[arg(long, short, env = "GURK_CONFIG")]
    config: Option<PathBuf>,
    /// Path to data directory (overrides config file's data_dir)
    ///
    /// Can also be set via GURK_DATA_DIR environment variable.
    #[arg(long, env = "GURK_DATA_DIR")]
    data_dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let mut args = Args::parse();

    let _guard = if args.verbosity {
        let file_appender = tracing_appender::rolling::never("./", "gurk.log");
        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
        tracing_subscriber::fmt::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(non_blocking)
            .with_ansi(false)
            .init();
        Some(guard)
    } else {
        None
    };

    log_panics::init();

    let (mut config, passphrase) = match args
        .config
        .take()
        .map(|p| {
            Config::load(&p).with_context(|| format!("failed to load config from {}", p.display()))
        })
        .transpose()?
        .or(Config::load_installed().context("failed to load config")?)
    {
        Some(config) => {
            let mut config = config.report_deprecated_keys();
            let passphrase = Passphrase::get(
                args.passphrase.take(),
                args.passphrase_command.take(),
                &mut config,
            )?;
            (config, passphrase)
        }
        None => onboarding::run()?,
    };

    // CLI --data-dir overrides config file and clears any hardcoded paths
    if let Some(data_dir) = args.data_dir.take() {
        config.data_dir = data_dir;
        // Clear sqlite config so db path is derived from data_dir
        config.sqlite = None;
    }

    let runtime = runtime::Builder::new_multi_thread()
        .thread_stack_size(8 * 1024 * 1024)
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(run(config, passphrase, args.relink, args.sync_contacts))
}

async fn is_online() -> bool {
    tokio::net::TcpStream::connect("detectportal.firefox.com:80")
        .await
        .is_ok()
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Event {
    Redraw,
    Click(MouseEvent),
    Input(KeyEvent),
    Paste(String),
    Message(Box<Content>),
    Resize { cols: u16, rows: u16 },
    Quit(Option<anyhow::Error>),
    ContactsRequested(DateTime<Utc>),
    ContactsReceived(Option<Vec<Uuid>>),
    Tick,
    AppEvent(gurk::event::Event),
}

async fn request_contacts(
    manager: &dyn SignalManager,
    next: &std::cell::Cell<tokio::time::Instant>,
) -> anyhow::Result<()> {
    tokio::time::sleep_until(next.get()).await;
    // The stream can disconnect and cancel this request before it completes.
    next.set(tokio::time::Instant::now() + CONTACT_SYNC_RETRY);
    tokio::time::timeout(
        Duration::from_secs(20),
        manager.clone_boxed().request_contacts(),
    )
    .await?
}

async fn run(
    config: Config,
    passphrase: Passphrase,
    relink: bool,
    sync_contacts: bool,
) -> anyhow::Result<()> {
    fs::create_dir_all(&config.data_dir).context("could not create data dir")?;
    let local_pool = LocalPool::new();

    let mut signal_manager =
        signal::ensure_linked_device(relink, local_pool.clone(), &config, &passphrase).await?;

    let mut storage: Box<dyn Storage> = {
        let url = match config
            .sqlite
            .as_ref()
            .map(|sqlite_config| sqlite_config.url.clone())
        {
            Some(url) => url,
            None => Url::from_file_path(config.gurk_db_path())
                .map_err(|_| anyhow!("failed to convert gurk db path to url"))?,
        };

        debug!(%url, "opening sqlite data storage");
        let sqlite_storage = SqliteStorage::maybe_encrypt_and_open(&url, &passphrase, false)
            .await
            .with_context(|| format!("failed to open sqlite data storage at: {url}"))?;
        Box::new(sqlite_storage)
    };

    sync_from_signal(&*signal_manager, &mut *storage).await;

    let (mut app, mut app_events) = App::try_new(config, signal_manager.clone_boxed(), storage)?;
    app.populate_names_cache().await;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(100);
    let elapsed = app
        .storage
        .metadata()
        .contacts_sync_request_at
        .filter(|_| !sync_contacts && !relink)
        .and_then(|at| (Utc::now() - at).to_std().ok())
        .unwrap_or(CONTACT_SYNC_INTERVAL);
    let inner_tx = tx.clone();
    local_pool.spawn(move || async move {
        let mut backoff = Backoff::new();
        let next = std::cell::Cell::new(tokio::time::Instant::now() + CONTACT_SYNC_INTERVAL.saturating_sub(elapsed));
        loop {
            let mut messages = if !is_online().await {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                continue;
            } else {
                match signal_manager.receive_messages().await {
                    Ok(messages) => {
                        info!("connected and listening for incoming messages");
                        messages
                    }
                    Err(e) => {
                        let e = e.context(
                            "failed to initialize the stream of Signal messages.\n\
                            Maybe the device was unlinked? Please try to restart with \
                            '--relink` flag.",
                        );
                        inner_tx
                            .send(Event::Quit(Some(e)))
                            .await
                            .expect("logic error: events channel closed");
                        return;
                    }
                }
            };

            // Keep polling Presage while the primary device is being contacted.
            let request = request_contacts(&*signal_manager, &next);
            tokio::pin!(request);
            loop {
                let event = select! {
                    result = &mut request => {
                        let delay = if result.is_ok() { CONTACT_SYNC_INTERVAL } else { CONTACT_SYNC_RETRY };
                        next.set(tokio::time::Instant::now() + delay);
                        request.set(request_contacts(&*signal_manager, &next));
                        if result.is_err() {
                            warn!("failed to request contacts, scheduling retry");
                            continue;
                        }
                        Event::ContactsRequested(Utc::now())
                    }
                    received = messages.next() => match received {
                        Some(Received::Content(content)) => Event::Message(content),
                        Some(Received::Contacts { saved, .. }) => {
                            if saved.is_none() {
                                warn!("incomplete contact sync, scheduling retry");
                                next.set(tokio::time::Instant::now() + CONTACT_SYNC_RETRY);
                                request.set(request_contacts(&*signal_manager, &next));
                            }
                            Event::ContactsReceived(saved)
                        }
                        Some(Received::QueueEmpty) => continue,
                        Some(Received::DecryptionError(service_id)) => {
                            error!(?service_id, "Received decryption error");
                            continue;
                        }
                        None => break,
                    }
                };
                if !matches!(event, Event::ContactsRequested(_)) {
                    backoff.reset();
                }
                if inner_tx.send(event).await.is_err() {
                    return;
                }
            }

            let after = backoff.get();
            error!(?after, "messages channel disconnected. trying to reconnect");
            tokio::time::sleep(after).await;
        }
    });

    enable_raw_mode()?;
    let _raw_mode_guard = scopeguard::guard((), |_| {
        disable_raw_mode().unwrap();
    });

    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    // Clear before spawning the event reader: Terminal::clear queries the cursor position (ESC[6n)
    // and reads the reply back from stdin. Spawned event reader consumes that reply and the query
    // times out.
    terminal.clear()?;

    // Detect the terminal graphics protocol; this also reads the reply from stdin, so it must happen
    // before spawning the event reader. The query blocks for up to 2s, so it runs off the runtime.
    //
    // A terminal that does not answer is not an error: the picker falls back to halfblocks, and
    // only I/O errors disable images. On such a terminal, ratatui-image (11.1) leaves its query
    // thread blocked reading stdin, which swallows the first key press.
    if app.is_images_enabled() {
        match tokio::task::spawn_blocking(ratatui_image::picker::Picker::from_query_stdio).await? {
            Ok(picker) => app.set_image_picker(picker),
            Err(error) => warn!(%error, "inline images disabled: failed to query terminal"),
        }
    }

    // Stored reader so it can be aborted before launching an external editor (otherwise both
    // processes compete for stdin and the editor ends up missing keystrokes).
    let spawn_event_reader = {
        let tx = tx.clone();
        move || {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut reader = EventStream::new().fuse();
                while let Some(event) = reader.next().await {
                    match event {
                        Ok(CEvent::Key(key)) => tx.send(Event::Input(key)).await.unwrap(),
                        Ok(CEvent::Resize(cols, rows)) => {
                            tx.send(Event::Resize { cols, rows }).await.unwrap()
                        }
                        Ok(CEvent::Mouse(button)) => tx.send(Event::Click(button)).await.unwrap(),
                        Ok(CEvent::Paste(content)) => tx.send(Event::Paste(content)).await.unwrap(),
                        _ => (),
                    }
                }
            })
        }
    };
    let mut event_reader_handle = spawn_event_reader();

    let mut res = Ok(()); // result on quit
    let mut last_render_at = Instant::now();
    let mut last_save_at = Instant::now();
    let is_render_spawned = Arc::new(AtomicBool::new(false));

    let tick_tx = tx.clone();
    // Tick to trigger receipt sending
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(RECEIPT_BUDGET);
        loop {
            interval.tick().await;
            if tick_tx.send(Event::Tick).await.is_err() {
                break;
            }
        }
    });

    let mut expire_tick_counter: u64 = 0;

    loop {
        // render
        let left_frame_budget = FRAME_BUDGET.checked_sub(last_render_at.elapsed());
        if let Some(budget) = left_frame_budget {
            // skip frames that render too fast
            if !is_render_spawned.load(Ordering::Relaxed) {
                let tx = tx.clone();
                let is_render_spawned = is_render_spawned.clone();
                is_render_spawned.store(true, Ordering::Relaxed);
                tokio::spawn(async move {
                    // Redraw message is needed to make sure that we render the skipped frame
                    // if it was the last frame in the rendering budget window.
                    tokio::time::sleep(budget).await;
                    tx.send(Event::Redraw)
                        .await
                        .expect("logic error: events channel closed");
                    is_render_spawned.store(false, Ordering::Relaxed);
                });
            }
        } else {
            if app.should_clear {
                // Don't use Terminal::clear: it queries the cursor position, and the reply is
                // consumed by the running event reader, so the query times out.
                terminal.backend_mut().clear_region(ClearType::All)?;
                terminal.swap_buffers();
                app.should_clear = false;
                app.reset_images();
            }
            terminal.draw(|f| ui::draw(f, &mut app))?;
            let image_commands = app.take_image_commands();
            if !image_commands.is_empty() {
                let backend = terminal.backend_mut();
                backend.write_all(image_commands.as_bytes())?;
                std::io::Write::flush(backend)?;
            }
            last_render_at = Instant::now();
        }

        let event = select! {
            v = rx.recv() => v,
            v = app_events.recv() => v.map(Event::AppEvent),
        };

        match event {
            Some(Event::Tick) => {
                app.step_receipts();
                app.expire_typing_indicators();
                expire_tick_counter += 1;
                if expire_tick_counter >= 5 {
                    expire_tick_counter = 0;
                    app.activate_expire_timers();
                    app.expire_messages();
                }
            }
            Some(Event::Click(event)) => match event.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let col = event.column;
                    let row = event.row;
                    if let Some(channel_idx) =
                        ui::coords_within_channels_view(terminal.get_frame().area(), col, row)
                            .map(|(_, row)| row as usize)
                            .filter(|&idx| idx < app.channels.items.len())
                    {
                        let old = app.selected_channel_id();
                        app.channels.state.select(Some(channel_idx));
                        let new = app.selected_channel_id();
                        app.swap_channel_draft(old, new);
                        app.on_channel_changed();
                        app.reset_unread_messages();
                    }
                }
                MouseEventKind::ScrollUp => {
                    if event.column
                        < terminal.get_frame().area().width / ui::CHANNEL_VIEW_RATIO as u16
                    {
                        app.select_previous_channel()
                    } else {
                        app.on_pgup()
                    }
                }
                MouseEventKind::ScrollDown => {
                    if event.column
                        < terminal.get_frame().area().width / ui::CHANNEL_VIEW_RATIO as u16
                    {
                        app.select_next_channel()
                    } else {
                        app.on_pgdn()
                    }
                }
                _ => {}
            },
            Some(Event::Input(
                event @ KeyEvent {
                    kind: KeyEventKind::Press,
                    ..
                },
            )) => app.on_key(event).await?,
            Some(Event::Input(..)) => {}
            Some(Event::Paste(content)) => {
                let multi_line_state = app.is_multiline_input;
                app.is_multiline_input = true;
                content.chars().for_each(|c| app.get_input().put_char(c));
                app.is_multiline_input = multi_line_state;
            }
            Some(Event::Message(content)) => {
                if let Err(e) = app.on_message(content).await {
                    error!("failed on incoming message: {}", e);
                }
            }
            Some(Event::Resize { .. }) | Some(Event::Redraw) => {
                // will just redraw the app
            }
            Some(Event::Quit(e)) => {
                if let Some(e) = e {
                    res = Err(e);
                };
                break;
            }
            Some(Event::ContactsReceived(saved)) => {
                if saved.is_none() {
                    let mut metadata = app.storage.metadata();
                    metadata.contacts_sync_request_at = None;
                    app.storage.store_metadata(&metadata);
                }
                app.refresh_contacts(saved).await;
            }
            Some(Event::ContactsRequested(at)) => {
                let mut metadata = app.storage.metadata();
                metadata.contacts_sync_request_at.replace(at);
                app.storage.store_metadata(&metadata);
                info!(%at, "requested contacts");
            }
            Some(Event::AppEvent(event)) => {
                if let Err(error) = app.handle_event(event) {
                    error!(%error, "failed to handle app event");
                }
            }
            None => {
                break;
            }
        }

        app.ensure_message_window_filled();

        if app.open_editor_requested {
            app.open_editor_requested = false;
            let initial_content = app.input.data.clone();

            // Abort event reader BEFORE releasing the terminal so editor gets
            // exclusive access to stdin (no stolen keystrokes).
            event_reader_handle.abort();
            let _ = event_reader_handle.await;

            execute!(
                terminal.backend_mut(),
                LeaveAlternateScreen,
                DisableMouseCapture
            )?;
            terminal.show_cursor()?;
            disable_raw_mode()?;

            // editor on blocking thread (edit::edit spawns subprocess + waits)
            let edit_result =
                tokio::task::spawn_blocking(move || edit::edit(initial_content)).await?;

            enable_raw_mode()?;
            execute!(
                terminal.backend_mut(),
                EnterAlternateScreen,
                EnableMouseCapture
            )?;
            terminal.clear()?;
            app.reset_images();

            event_reader_handle = spawn_event_reader();
            if let Ok(text) = edit_result {
                let text = text.trim_end_matches('\n').to_string();
                app.input.data = text;
                app.input.on_end();
            }
        }

        if last_save_at.elapsed() > SAVE_BUDGET || app.should_quit {
            app.storage.save();
            last_save_at = Instant::now();
        }

        if app.should_quit {
            break;
        }
    }

    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )
    .unwrap();
    terminal.show_cursor().unwrap();

    res
}
