mod auth;

use std::{
    collections::VecDeque,
    env,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::Local;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures_util::{SinkExt, StreamExt};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Terminal,
};
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};

const TWITCH_IRC_URL: &str = "wss://premiere-ecoute.fr/twitch";
const MAX_MESSAGES: usize = 500;

#[derive(Clone)]
struct ChatMessage {
    timestamp: String,
    username: String,
    text: String,
}

enum InputMode {
    Normal,
    Typing,
}

struct App {
    messages: VecDeque<ChatMessage>,
    scroll: usize,
    channel: String,
    status: String,
    input: String,
    input_mode: InputMode,
    nick: String,
    discrete: bool,
    paused: bool,
}

impl App {
    fn new(channel: String, nick: String) -> Self {
        Self {
            messages: VecDeque::new(),
            scroll: 0,
            channel,
            status: "Connecting...".to_string(),
            input: String::new(),
            input_mode: InputMode::Normal,
            nick,
            discrete: false,
            paused: false,
        }
    }

    fn push_message(&mut self, msg: ChatMessage) {
        if self.messages.len() >= MAX_MESSAGES {
            self.messages.pop_front();
        }
        self.messages.push_back(msg);
    }

    fn scroll_up(&mut self) {
        self.scroll = self.scroll.saturating_add(1);
    }

    fn scroll_down(&mut self) {
        self.scroll = self.scroll.saturating_sub(1);
    }
}

fn parse_irc_message(raw: &str) -> Option<ChatMessage> {
    let line = raw.trim();

    let line = if line.starts_with('@') {
        line.splitn(2, ' ').nth(1)?.trim()
    } else {
        line
    };

    if !line.contains("PRIVMSG") {
        return None;
    }

    let without_colon = line.strip_prefix(':')?;
    let mut parts = without_colon.splitn(2, ' ');
    let hostmask = parts.next()?;
    let rest = parts.next()?.trim();

    let username = hostmask.splitn(2, '!').next().unwrap_or(hostmask);

    if !rest.starts_with("PRIVMSG") {
        return None;
    }

    let after_privmsg = rest.strip_prefix("PRIVMSG")?.trim();
    let text = after_privmsg.splitn(2, " :").nth(1)?;

    Some(ChatMessage {
        timestamp: Local::now().format("%H:%M:%S").to_string(),
        username: username.to_string(),
        text: text.to_string(),
    })
}

async fn twitch_connect(
    channel: String,
    tx: mpsc::UnboundedSender<ChatMessage>,
    status_tx: mpsc::UnboundedSender<String>,
    mut send_rx: mpsc::UnboundedReceiver<String>,
) -> Result<()> {
    let oauth_token = env::var("TWITCH_OAUTH_TOKEN").ok();
    let nick = env::var("TWITCH_NICK").unwrap_or_else(|_| "justinfan12345".to_string());

    let (ws_stream, _) = connect_async(TWITCH_IRC_URL)
        .await
        .context("Failed to connect to Twitch IRC")?;

    let (mut write, mut read) = ws_stream.split();

    // Twitch requires: PASS → NICK → then capabilities
    if let Some(token) = &oauth_token {
        let pass = if token.starts_with("oauth:") {
            token.clone()
        } else {
            format!("oauth:{}", token)
        };
        write.send(Message::Text(format!("PASS {}", pass))).await?;
    } else {
        write.send(Message::Text("PASS SCHMOOPIIE".into())).await?;
    }
    write.send(Message::Text(format!("NICK {}", nick))).await?;
    write
        .send(Message::Text(
            "CAP REQ :twitch.tv/tags twitch.tv/commands".into(),
        ))
        .await?;

    let channel_name = if channel.starts_with('#') {
        channel.clone()
    } else {
        format!("#{}", channel)
    };
    write
        .send(Message::Text(format!("JOIN {}", channel_name)))
        .await?;

    let _ = status_tx.send(format!("Connected to {}", channel_name));

    loop {
        tokio::select! {
            // Incoming IRC messages
            msg = read.next() => {
                let Some(msg) = msg else { break };
                let msg = msg?;
                if let Message::Text(text) = msg {
                    for line in text.lines() {
                        if line.starts_with("PING") {
                            let pong = line.replacen("PING", "PONG", 1);
                            write.send(Message::Text(pong)).await?;
                            continue;
                        }
                        // Surface auth/server notices as status messages
                        if line.contains("NOTICE") {
                            if let Some(notice) = line.splitn(2, " :").nth(1) {
                                let _ = status_tx.send(format!("NOTICE: {}", notice.trim()));
                            }
                            continue;
                        }
                        if let Some(chat_msg) = parse_irc_message(line) {
                            let _ = tx.send(chat_msg);
                        }
                    }
                }
            }
            // Outgoing messages from the UI
            Some(text) = send_rx.recv() => {
                write
                    .send(Message::Text(format!("PRIVMSG {} :{}", channel_name, text)))
                    .await?;
            }
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    // If no token, run the OAuth flow first (before entering TUI)
    if env::var("TWITCH_OAUTH_TOKEN").is_err() {
        let client_id = env::var("TWITCH_CLIENT_ID")
            .context("TWITCH_CLIENT_ID not set in .env and no TWITCH_OAUTH_TOKEN found")?;
        auth::run_oauth_flow(&client_id).await?;
    }

    let nick = env::var("TWITCH_NICK").unwrap_or_else(|_| "justinfan12345".to_string());

    // Enter TUI
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Channel picker — use CLI arg if provided, otherwise show picker screen
    let channel = match env::args().nth(1) {
        Some(c) => c,
        None => {
            let ch = run_channel_picker(&mut terminal).await;
            match ch {
                Ok(Some(c)) => c,
                _ => {
                    disable_raw_mode()?;
                    execute!(terminal.backend_mut(), LeaveAlternateScreen, DisableMouseCapture)?;
                    terminal.show_cursor()?;
                    return Ok(());
                }
            }
        }
    };

    let app = Arc::new(Mutex::new(App::new(channel.clone(), nick)));

    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel::<ChatMessage>();
    let (status_tx, mut status_rx) = mpsc::unbounded_channel::<String>();
    let (send_tx, send_rx) = mpsc::unbounded_channel::<String>();

    let channel_clone = channel.clone();
    tokio::spawn(async move {
        if let Err(e) = twitch_connect(channel_clone, msg_tx, status_tx, send_rx).await {
            eprintln!("Connection error: {}", e);
        }
    });

    let result = run_app(&mut terminal, app, &mut msg_rx, &mut status_rx, send_tx).await;

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    result
}

async fn run_channel_picker(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
) -> Result<Option<String>> {
    let mut input = String::new();

    loop {
        terminal.draw(|f| ui_channel_picker(f, &input))?;

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Esc => return Ok(None),
                    KeyCode::Enter => {
                        let channel = input.trim().to_string();
                        if !channel.is_empty() {
                            return Ok(Some(channel));
                        }
                    }
                    KeyCode::Backspace => {
                        input.pop();
                    }
                    KeyCode::Char(c) => {
                        input.push(c);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn ui_channel_picker(f: &mut ratatui::Frame, input: &str) {
    let area = f.area();

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Twitch Chat ")
        .style(Style::default().fg(Color::Rgb(169, 112, 255)));
    f.render_widget(block, area);

    let inner = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(35),
            Constraint::Length(1),  // label
            Constraint::Length(3),  // input box
            Constraint::Length(1),  // hint
            Constraint::Percentage(35),
        ])
        .split(area);

    let label = Paragraph::new("Enter channel name:")
        .style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD))
        .alignment(ratatui::layout::Alignment::Center);
    f.render_widget(label, inner[1]);

    // Centered input box
    let input_area = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(25),
            Constraint::Percentage(50),
            Constraint::Percentage(25),
        ])
        .split(inner[2])[1];

    let input_widget = Paragraph::new(input)
        .style(Style::default().fg(Color::Yellow))
        .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::Yellow)));
    f.render_widget(input_widget, input_area);

    // Cursor inside the box (x+1, y+1 to account for borders)
    f.set_cursor_position((input_area.x + 1 + input.len() as u16, input_area.y + 1));

    let hint = Paragraph::new("Enter to join  •  Esc to quit")
        .style(Style::default().fg(Color::DarkGray))
        .alignment(ratatui::layout::Alignment::Center);
    f.render_widget(hint, inner[3]);
}

async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: Arc<Mutex<App>>,
    msg_rx: &mut mpsc::UnboundedReceiver<ChatMessage>,
    status_rx: &mut mpsc::UnboundedReceiver<String>,
    send_tx: mpsc::UnboundedSender<String>,
) -> Result<()> {
    loop {
        {
            let mut app = app.lock().unwrap();
            while let Ok(msg) = msg_rx.try_recv() {
                if !app.paused {
                    app.push_message(msg);
                }
            }
            while let Ok(status) = status_rx.try_recv() {
                app.status = status;
            }
        }

        {
            let app = app.lock().unwrap();
            terminal.draw(|f| ui(f, &app))?;
        }

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                let mode = {
                    let app = app.lock().unwrap();
                    matches!(app.input_mode, InputMode::Typing)
                };

                if mode {
                    match key.code {
                        KeyCode::Esc => {
                            app.lock().unwrap().input_mode = InputMode::Normal;
                        }
                        KeyCode::Enter => {
                            let text = {
                                let mut a = app.lock().unwrap();
                                let t = a.input.trim().to_string();
                                a.input.clear();
                                a.input_mode = InputMode::Normal;
                                t
                            };
                            if !text.is_empty() {
                                // Show our own message locally
                                let nick = app.lock().unwrap().nick.clone();
                                app.lock().unwrap().push_message(ChatMessage {
                                    timestamp: Local::now().format("%H:%M:%S").to_string(),
                                    username: nick,
                                    text: text.clone(),
                                });
                                let _ = send_tx.send(text);
                            }
                        }
                        KeyCode::Backspace => {
                            if key.modifiers.contains(KeyModifiers::CONTROL) {
                                // Ctrl+Backspace: delete last word
                                let mut a = app.lock().unwrap();
                                let s = a.input.trim_end().to_string();
                                let trimmed = s.trim_end_matches(|c: char| !c.is_whitespace());
                                a.input = trimmed.to_string();
                            } else {
                                app.lock().unwrap().input.pop();
                            }
                        }
                        KeyCode::Char(c) => {
                            app.lock().unwrap().input.push(c);
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Char('Q') => break,
                        KeyCode::Char('i') | KeyCode::Enter => {
                            app.lock().unwrap().input_mode = InputMode::Typing;
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            app.lock().unwrap().scroll_up();
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            app.lock().unwrap().scroll_down();
                        }
                        KeyCode::PageUp => {
                            let mut a = app.lock().unwrap();
                            for _ in 0..10 {
                                a.scroll_up();
                            }
                        }
                        KeyCode::PageDown => {
                            let mut a = app.lock().unwrap();
                            for _ in 0..10 {
                                a.scroll_down();
                            }
                        }
                        KeyCode::End | KeyCode::Char('G') => {
                            app.lock().unwrap().scroll = 0;
                        }
                        KeyCode::Char('d') => {
                            let mut a = app.lock().unwrap();
                            a.discrete = !a.discrete;
                        }
                        KeyCode::Char('s') => {
                            let mut a = app.lock().unwrap();
                            a.paused = !a.paused;
                        }
                        KeyCode::Char('c') => {
                            let mut a = app.lock().unwrap();
                            a.messages.clear();
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    Ok(())
}

fn ui(f: &mut ratatui::Frame, app: &App) {
    let area = f.area();

    let typing = matches!(app.input_mode, InputMode::Typing);
    let gray = Style::default().fg(Color::DarkGray);
    let lila = Color::Rgb(169, 112, 255);

    if app.discrete {
        // Discrete mode: no header, messages fill the screen, no footer
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(area);

        let inner_height = chunks[0].height as usize;
        let total = app.messages.len();
        let scroll = app.scroll.min(total.saturating_sub(inner_height));
        let end = total.saturating_sub(scroll);
        let start = end.saturating_sub(inner_height);

        let items: Vec<ListItem> = app
            .messages
            .iter()
            .skip(start)
            .take(end - start)
            .map(|msg| {
                let text = msg.text.to_lowercase();
                let line = Line::from(vec![
                    Span::styled(format!("{}: ", msg.username.to_lowercase()), gray),
                    Span::styled(text, gray),
                ]);
                ListItem::new(line)
            })
            .collect();

        f.render_widget(List::new(items), chunks[0]);

        // Minimal input line when typing
        if typing {
            let input_widget = Paragraph::new(format!("> {}", app.input)).style(gray);
            f.render_widget(input_widget, chunks[1]);
            f.set_cursor_position((chunks[1].x + 2 + app.input.len() as u16, chunks[1].y));
        }
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3), // header
                Constraint::Min(0),    // messages
                Constraint::Length(3), // input box
                Constraint::Length(1), // footer
            ])
            .split(area);

        // Header
        let header = Paragraph::new(format!(" #{}", app.channel))
            .style(Style::default().fg(lila).add_modifier(Modifier::BOLD))
            .block(Block::default().borders(Borders::ALL).title("Twitch Chat"));
        f.render_widget(header, chunks[0]);

        // Messages
        let inner_height = chunks[1].height.saturating_sub(2) as usize;
        let total = app.messages.len();
        let scroll = app.scroll.min(total.saturating_sub(inner_height));
        let end = total.saturating_sub(scroll);
        let start = end.saturating_sub(inner_height);

        let items: Vec<ListItem> = app
            .messages
            .iter()
            .skip(start)
            .take(end - start)
            .map(|msg| {
                let line = Line::from(vec![
                    Span::styled(format!("[{}] ", msg.timestamp), gray),
                    Span::styled(
                        format!("{}: ", msg.username),
                        Style::default().fg(lila).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(msg.text.clone()),
                ]);
                ListItem::new(line)
            })
            .collect();

        let messages_widget = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!("Messages ({}/{})", total, MAX_MESSAGES)),
        );
        f.render_widget(messages_widget, chunks[1]);

        // Input box
        let input_style = if typing { Style::default().fg(Color::Yellow) } else { gray };
        let input_title = if typing { "Send (Enter ✓  Esc cancel)" } else { "Message (i or Enter to type)" };
        let input_widget = Paragraph::new(app.input.as_str())
            .style(input_style)
            .block(Block::default().borders(Borders::ALL).title(input_title));
        f.render_widget(input_widget, chunks[2]);

        if typing {
            f.set_cursor_position((chunks[2].x + 1 + app.input.len() as u16, chunks[2].y + 1));
        }

        // Footer
        let scroll_hint = if app.scroll > 0 {
            format!(" ↑{} lines — G to bottom", app.scroll)
        } else {
            " live".to_string()
        };
        let pause_hint = if app.paused { "  [PAUSED]" } else { "" };
        let footer_text = if typing {
            format!(" typing...  |  {}  |  {}{}", app.status, scroll_hint, pause_hint)
        } else {
            format!(
                " q quit  d discrete  s pause  i/Enter type  ↑/k ↓/j  G bottom  |  {}  |  {}{}",
                app.status, scroll_hint, pause_hint
            )
        };
        f.render_widget(Paragraph::new(footer_text).style(gray), chunks[3]);
    }
}
