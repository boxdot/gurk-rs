//! Draw the UI

use std::fmt;
use std::path::PathBuf;

use chrono::Datelike;
use itertools::Itertools;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, List, ListDirection, ListItem, Paragraph};
use ratatui::{Frame, widgets::ListState};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    widgets::Padding,
};
use ratatui::{
    style::{Color, Modifier, Style},
    widgets::Wrap,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

use crate::app::App;
use crate::channels::SelectChannel;
use crate::command::{Command, WindowMode};
use crate::cursor::Cursor;
use crate::data::{AssociatedValue, Message};
use crate::receipt::{Receipt, ReceiptEvent};
use crate::search::SearchMessages;
use crate::storage::{MessageId, Storage};
use crate::util::utc_timestamp_msec_to_local;

use super::CHANNEL_VIEW_RATIO;
use super::name_resolver::NameResolver;

/// The main function drawing the UI for each frame
pub fn draw(f: &mut Frame, app: &mut App) {
    if app.is_help() {
        // Display shortcut panel
        let chunks = Layout::default()
            .constraints([
                Constraint::Percentage(5),
                Constraint::Percentage(90),
                Constraint::Percentage(5),
            ])
            .direction(Direction::Horizontal)
            .split(f.area());
        draw_help(f, app, chunks[1]);
        return;
    }

    let chunks = if app.is_channel_list_shown() {
        Layout::default()
            .constraints([
                Constraint::Ratio(1, CHANNEL_VIEW_RATIO),
                Constraint::Ratio(3, CHANNEL_VIEW_RATIO),
            ])
            .direction(Direction::Horizontal)
            .split(f.area())
    } else {
        Layout::default()
            .constraints([Constraint::Percentage(100)])
            .direction(Direction::Horizontal)
            .split(f.area())
    };

    if app.is_channel_list_shown() {
        draw_channels(f, app, chunks[0]);
        draw_chat(f, app, chunks[1]);
    } else {
        draw_chat(f, app, chunks[0]);
    }

    if app.select_channel.is_shown {
        draw_select_channel_popup(f, &mut app.select_channel);
    }
    if app.search_messages.is_shown {
        draw_search_popup(f, &mut app.search_messages, &*app.storage);
    }
}

fn draw_select_channel_popup(f: &mut Frame, select_channel: &mut SelectChannel) {
    let area = centered_rect(60, 60, f.area());
    let chunks = Layout::default()
        .constraints([Constraint::Length(1 + 2), Constraint::Min(0)])
        .direction(Direction::Vertical)
        .split(area);
    f.render_widget(Clear, area);
    let input = Paragraph::new(Text::from(select_channel.input.data.clone())).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Select channel"),
    );
    f.render_widget(input, chunks[0]);
    let cursor = &select_channel.input.cursor;
    f.set_cursor_position((
        chunks[0].x + cursor.col as u16 + 1,
        chunks[0].y + cursor.line as u16 + 1,
    ));
    let items: Vec<_> = select_channel.filtered_names().map(ListItem::new).collect();
    match select_channel.state.selected() {
        Some(idx) if items.len() <= idx => {
            select_channel.state.select(items.len().checked_sub(1));
        }
        None if !items.is_empty() => {
            select_channel.state.select(Some(0));
        }
        _ => (),
    }
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL))
        .highlight_style(Style::default().reversed());
    f.render_stateful_widget(list, chunks[1], &mut select_channel.state);
}

fn draw_search_popup(f: &mut Frame, search: &mut SearchMessages, storage: &dyn Storage) {
    let area = centered_rect(70, 70, f.area());
    let chunks = Layout::default()
        .constraints([Constraint::Length(1 + 2), Constraint::Min(0)].as_ref())
        .direction(Direction::Vertical)
        .split(area);
    f.render_widget(Clear, area);
    let title = if search.results.is_empty() {
        "Search (Enter to search)"
    } else {
        "Search (Enter to jump)"
    };
    let input = Paragraph::new(Text::from(search.input.data.clone())).block(
        Block::default()
            .borders(Borders::ALL)
            .title(title),
    );
    f.render_widget(input, chunks[0]);
    let cursor = &search.input.cursor;
    f.set_cursor_position((
        chunks[0].x + cursor.col as u16 + 1,
        chunks[0].y + cursor.line as u16 + 1,
    ));
    let items: Vec<_> = search
        .results
        .iter()
        .map(|msg| {
            let from_name = storage
                .name(msg.from_id)
                .unwrap_or_else(|| "Unknown".to_string());
            let preview = msg
                .message
                .as_deref()
                .unwrap_or("[attachment]")
                .chars()
                .take(50)
                .collect::<String>();
            ListItem::new(format!("{}: {}", from_name, preview))
        })
        .collect();
    match search.state.selected() {
        Some(idx) if items.len() <= idx => {
            search.state.select(items.len().checked_sub(1));
        }
        None if !items.is_empty() => {
            search.state.select(Some(0));
        }
        _ => (),
    }
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL))
        .highlight_style(Style::default().reversed());
    f.render_stateful_widget(list, chunks[1], &mut search.state);
}

fn draw_channels(f: &mut Frame, app: &mut App, area: Rect) {
    let channel_list_width = area.width.saturating_sub(2) as usize;
    let channels = app.channels().iter().map(|channel| {
        let unread_messages_label = if channel.unread_messages != 0 {
            format!(" ({})", channel.unread_messages)
        } else {
            String::new()
        };
        let mute_label = if channel.muted { " [M]" } else { "" };
        let typing_label = if channel.is_writing() { " [T]" } else { "" };
        let suffix = format!("{unread_messages_label}{mute_label}{typing_label}");
        let channel_name = app.channel_name(channel);
        let label = format!("{channel_name}{suffix}");
        let label_width = label.width();
        let label = if label_width <= channel_list_width || suffix.is_empty() {
            label
        } else {
            let diff = label_width - channel_list_width;
            let mut end = channel.name.width().saturating_sub(diff);
            while !channel.name.is_char_boundary(end) {
                end += 1;
            }
            format!("{}{}", &channel.name[0..end], suffix)
        };
        ListItem::new(label)
    });

    let channels = List::new(channels)
        .block(Block::default().borders(Borders::ALL).title("Channels"))
        .highlight_style(Style::default().reversed());
    let no_channels = channels.is_empty();
    f.render_stateful_widget(channels, area, &mut app.channels.state);

    if no_channels {
        f.render_widget(
            Paragraph::new("No channels\n(Channels will be added on incoming messages)")
                .wrap(Wrap { trim: true })
                .centered()
                .block(Block::default().padding(Padding::top(area.height / 2))),
            area,
        );
    };
}

fn wrap(text: &str, mut cursor: Cursor, width: usize) -> (String, Cursor, usize) {
    let mut res = String::new();

    let mut line = 0;
    let mut col = 0;

    for grapheme in text.graphemes(true) {
        // current line too long => wrap
        if col > 0 && col % width == 0 {
            res.push('\n');

            // adjust cursor
            if line < cursor.line {
                cursor.line += 1;
                cursor.idx += 1;
            } else if line == cursor.line && col <= cursor.col {
                cursor.line += 1;
                cursor.col -= col;
                cursor.idx += 1;
            }

            line += 1;
            col = 0;
        }

        if grapheme == "\n" {
            line += 1;
            col = 0;
        } else {
            col += grapheme.width();
        }
        res.push_str(grapheme);
    }

    // special case: cursor is at the end of the text and overflows `width`
    if cursor.idx == res.len() && cursor.col == width {
        res.push('\n');
        cursor.line += 1;
        cursor.col = 0;
        cursor.idx += 1;
        line += 1;
    }

    (res, cursor, line + 1)
}

fn draw_chat(f: &mut Frame, app: &mut App, area: Rect) {
    let text_width = area.width.saturating_sub(2) as usize;
    let (wrapped_input, cursor, num_input_lines) =
        wrap(&app.input.data, app.input.cursor.clone(), text_width);

    let chunks = Layout::default()
        .constraints([
            Constraint::Min(0),
            Constraint::Length(num_input_lines as u16 + 2),
        ])
        .direction(Direction::Vertical)
        .split(area);

    draw_messages(f, app, chunks[0]);

    let title = match (app.is_editing(), app.is_multiline_input) {
        (true, true) => "Input (Editing, Multiline)",
        (true, false) => "Input (Editing)",
        (false, true) => "Input (Multiline)",
        (false, false) => "Input",
    };

    let input = Paragraph::new(Text::from(wrapped_input))
        .block(Block::default().borders(Borders::ALL).title(title));
    f.render_widget(input, chunks[1]);
    if !app.select_channel.is_shown {
        f.set_cursor_position((
            chunks[1].x + cursor.col as u16 + 1,  // +1 for frame
            chunks[1].y + cursor.line as u16 + 1, // +1 for frame
        ));
    }
}

// TODO: This does IO and needs to be moved into App
fn prepare_receipts(app: &mut App) {
    let user_id = app.user_id;
    let Some(window) = app.window.as_ref() else {
        return;
    };
    let channel_id = window.channel_id();
    let viewport_bottom = app
        .positions
        .get(&channel_id)
        .and_then(|pos| pos.viewport_bottom);

    // viewport_bottom and everything older that's loaded
    let read_messages: Vec<Message> = window
        .iter_rev_from(viewport_bottom)
        .filter(|msg| matches!(msg.receipt, Receipt::Delivered) && msg.from_id != user_id)
        .map(|msg| {
            let mut msg = msg.clone();
            msg.receipt = Receipt::Read;
            msg
        })
        .collect();

    for message in read_messages {
        let from_id = message.from_id;
        let arrived_at = message.arrived_at;
        app.store_message(channel_id, message);
        app.add_receipt_event(ReceiptEvent::new(from_id, arrived_at, Receipt::Read));
    }
}

fn draw_messages(f: &mut Frame, app: &mut App, area: Rect) {
    // area without borders
    let height = area.height.saturating_sub(2) as usize;
    let width = area.width.saturating_sub(2) as usize;
    if height == 0 || width == 0 {
        return;
    }
    app.message_view_height = height;

    // to be removed because we don't want any IO in the rendering pass
    prepare_receipts(app);

    let Some(window) = app.window.as_ref() else {
        // No channel selected
        f.render_widget(
            Paragraph::new("No Channel selected")
                .block(
                    Block::bordered()
                        .title("Messages")
                        .padding(Padding::top(area.height / 2)),
                )
                .centered(),
            area,
        );
        return;
    };

    if window.is_empty() {
        // No messages
        f.render_widget(
            Paragraph::new("No messages")
                .block(
                    Block::bordered()
                        .title("Messages")
                        .padding(Padding::top(area.height / 2)),
                )
                .centered(),
            area,
        );
        return;
    }

    let pos = app
        .positions
        .entry(window.channel_id())
        .or_default()
        .clone();
    let selected = pos.selected;

    // calculate the bottom anchor
    let mut bottom = pos
        .viewport_bottom
        .unwrap_or_else(|| window.newest().expect("logic error: no messages"));
    if let Some(selected) = pos.selected
        && bottom < selected
    {
        // selected is newer than bottom => pull it to the bottom edge
        bottom = selected;
    }

    // build candidates and fit them into the viewport
    let (items, ats, heights, images) = build_candidates(app, bottom, width, height, pos.selected);
    let selected_pos = selected.and_then(|s| ats.iter().position(|&at| at == s));
    let (start, end) = fit_window(&heights, height, selected_pos);

    let visible = items[start..end].to_vec();
    let list = List::new(visible)
        .block(Block::default().title("Messages").borders(Borders::ALL))
        .highlight_style(Style::default().reversed())
        .direction(ListDirection::BottomToTop);
    let mut state = ListState::default();
    state.select(selected_pos.map(|s| s - start));
    f.render_stateful_widget(list, area, &mut state);

    // draw inline images over their reserved rows; the list is laid out bottom to top
    let inner_bottom = area.y + 1 + height as u16;
    let mut item_bottom = inner_bottom;
    for (item_height, placements) in heights[start..end].iter().zip(&images[start..end]) {
        let item_top = item_bottom.saturating_sub(*item_height as u16);
        for placement in placements {
            let y = item_top + placement.row as u16;
            if y < area.y + 1 || inner_bottom < y + placement.size.height {
                continue; // not fully visible
            }
            let image_area = Rect::new(
                area.x + 1 + placement.column,
                y,
                placement.size.width,
                placement.size.height,
            );
            app.images
                .render(f, &placement.path, placement.size, image_area);
        }
        item_bottom = item_top;
    }
    app.images.finish_frame();

    // update the bottom anchor but only when we are not sticking to the bottom
    let new_bottom = ats[start];
    let at_tail = window.at_newest() && window.newest() == Some(new_bottom);
    let channel_id = window.channel_id();
    app.positions.entry(channel_id).or_default().viewport_bottom = (!at_tail).then_some(new_bottom);
}

fn build_candidates(
    app: &App,
    bottom: u64,
    width: usize,
    height: usize,
    until: Option<u64>,
) -> (
    Vec<ListItem<'static>>,
    Vec<u64>,
    Vec<usize>,
    Vec<Vec<ImagePlacement>>,
) {
    let Some(window) = app.window.as_ref() else {
        return Default::default();
    };
    let channel_id = window.channel_id();

    let unread_messages = app
        .channel(channel_id)
        .map(|c| c.unread_messages as usize)
        .unwrap_or(0);

    // collect messages >= height and far enough to include `until`
    let mut candidates: Vec<&Message> = Vec::new();
    let mut seen_until = until.is_none();
    for message in window.iter_rev_from(Some(bottom)) {
        if Some(message.arrived_at) == until {
            seen_until = true;
        }
        candidates.push(message);
        if candidates.len() >= height && seen_until {
            break;
        }
    }

    // precalculate names for candidates
    let names = NameResolver::compute(
        app,
        candidates
            .iter()
            .map(|message| MessageId::new(channel_id, message.arrived_at)),
    );

    // message display options
    const TIME_WIDTH: usize = 6; // width of "00:00 "
    let mut prefix_width = TIME_WIDTH;
    if app.config.show_receipts {
        prefix_width += RECEIPT_WIDTH;
    }
    let prefix = " ".repeat(prefix_width);

    // Build items bottom-first, parallel arrived_at and height
    let mut items: Vec<ListItem<'static>> = Vec::new();
    let mut items_ats: Vec<u64> = Vec::new();
    let mut heights: Vec<usize> = Vec::new();
    let mut images: Vec<Vec<ImagePlacement>> = Vec::new();

    let mut candidates = candidates.iter().enumerate().peekable();
    while let Some((idx, msg)) = candidates.next() {
        // the iterator is reversed, so the peeked item is the older, *previous* message
        let prev_msg = candidates.peek();
        let date_division = display_date_line(
            msg.arrived_at,
            prev_msg.map(|(_, msg)| msg.arrived_at),
            width,
        );

        let new_messages_division =
            (unread_messages > 0 && unread_messages == idx + 1).then(|| {
                "-".repeat(prefix_width)
                    + "new messages"
                    + &"-".repeat(width.saturating_sub(prefix_width))
            });
        let show_receipt = ShowReceipt::from_msg(msg, app.user_id, app.config.show_receipts);

        if let Some(mut lines) = message_lines(
            &names,
            msg,
            &prefix,
            width,
            height,
            show_receipt,
            date_division,
            new_messages_division,
            app.config.colored_messages,
            app.config.replace_emoji_with_names,
        ) {
            let placements = add_image_rows(app, msg, prefix_width, width, height, &mut lines);
            heights.push(lines.len());
            items.push(ListItem::new(Text::from(lines)));
            items_ats.push(msg.arrived_at);
            images.push(placements);
        }
    }

    (items, items_ats, heights, images)
}

/// Inline image of a message: the image is drawn below the text over reserved empty rows
struct ImagePlacement {
    path: PathBuf,
    /// Row of the image relative to the top of the message
    row: usize,
    /// Column of the image relative to the left of the messages view, where the text starts
    column: u16,
    size: ratatui::layout::Size,
}

/// Appends empty rows for the inline images of the message's image attachments
fn add_image_rows(
    app: &App,
    msg: &Message,
    prefix_width: usize,
    width: usize,
    height: usize,
    lines: &mut Vec<Line<'static>>,
) -> Vec<ImagePlacement> {
    let mut placements = Vec::new();
    if msg.deleted || !app.images.is_enabled() {
        return placements;
    }
    let max_width = width.saturating_sub(prefix_width) as u16;
    for attachment in &msg.attachments {
        if !attachment.content_type.starts_with("image/") {
            continue;
        }
        let available_height = height.saturating_sub(lines.len()) as u16;
        let Some(size) = app
            .images
            .size(&attachment.filename, max_width, available_height)
        else {
            continue;
        };
        placements.push(ImagePlacement {
            path: attachment.filename.clone(),
            row: lines.len(),
            column: prefix_width as u16,
            size,
        });
        lines.extend((0..size.height).map(|_| Line::from("")));
    }
    placements
}

fn fit_window(heights: &[usize], height: usize, selected: Option<usize>) -> (usize, usize) {
    if heights.is_empty() {
        return (0, 0);
    }

    let mut rows = 0;
    let mut end = 0;
    while end < heights.len() && rows + heights[end] <= height {
        rows += heights[end];
        end += 1;
    }
    match selected {
        Some(selected) if end <= selected => {
            // selection is above the fold -> pin it to the top, fit downward
            let mut rows = 0;
            let mut start = selected;
            let mut i = selected;
            loop {
                if height < rows + heights[i] && i != selected {
                    break;
                }
                rows += heights[i];
                start = i;
                if i == 0 {
                    break;
                }
                i -= 1;
            }
            (start, selected.saturating_add(1))
        }
        _ => (0, end),
    }
}

fn display_time(timestamp: u64) -> String {
    utc_timestamp_msec_to_local(timestamp)
        .format("%R ")
        .to_string()
}

const RECEIPT_WIDTH: usize = 2;

/// Ternary state whether to show receipt for a message
enum ShowReceipt {
    // show receipt for this message
    Yes,
    // don't show receipt for this message
    No,
    // don't show receipt for any message
    Never,
}

impl ShowReceipt {
    fn from_msg(msg: &Message, user_id: Uuid, config_show_receipts: bool) -> Self {
        if config_show_receipts {
            if user_id == msg.from_id {
                Self::Yes
            } else {
                Self::No
            }
        } else {
            Self::Never
        }
    }
}

fn display_receipt(receipt: Receipt, show: ShowReceipt) -> &'static str {
    use ShowReceipt::*;
    match (show, receipt) {
        (Yes, Receipt::Nothing) => "  ",
        (Yes, Receipt::Sent) => "○ ",
        (Yes, Receipt::Delivered) => "◉ ",
        (Yes, Receipt::Read) => "● ",
        (No, _) => "  ",
        (Never, _) => "",
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn display_message(
    names: &NameResolver,
    msg: &Message,
    prefix: &str,
    width: usize,
    height: usize,
    show_receipt: ShowReceipt,
    date_division: Option<String>,
    unread_messages_division: Option<String>,
    colored_messages: bool,
    replace_emoji_with_names: bool,
) -> Option<ListItem<'static>> {
    message_lines(
        names,
        msg,
        prefix,
        width,
        height,
        show_receipt,
        date_division,
        unread_messages_division,
        colored_messages,
        replace_emoji_with_names,
    )
    .map(|lines| ListItem::new(Text::from(lines)))
}

#[allow(clippy::too_many_arguments)]
fn message_lines(
    names: &NameResolver,
    msg: &Message,
    prefix: &str,
    width: usize,
    height: usize,
    show_receipt: ShowReceipt,
    date_division: Option<String>,
    unread_messages_division: Option<String>,
    colored_messages: bool,
    replace_emoji_with_names: bool,
) -> Option<Vec<Line<'static>>> {
    let receipt = Span::styled(
        display_receipt(msg.receipt, show_receipt),
        Style::default().fg(Color::Yellow),
    );

    let time = Span::styled(
        display_time(msg.arrived_at),
        Style::default().fg(Color::Yellow),
    );

    let (from, from_color) = names.resolve(msg.from_id);

    let from_width = from.width();
    let from = Span::styled(from.into_owned(), Style::default().fg(from_color));
    let delimiter = Span::from(": ");

    // collect message text
    let mut text = if msg.deleted {
        String::from("[message deleted]")
    } else {
        let mut text = strip_ansi_escapes::strip_str(msg.message.as_deref().unwrap_or_default());
        if replace_emoji_with_names {
            text = crate::emoji::replace_emojis_with_names(&text).into_owned();
        }
        text = replace_mentions(msg, names, text);
        add_attachments(msg, &mut text);
        add_link_previews(msg, &mut text);
        if text.is_empty() {
            return None; // no text => nothing to render
        }
        add_reactions(msg, replace_emoji_with_names, &mut text);
        add_edited(msg, &mut text);
        text
    };
    add_expire_countdown(msg, &mut text);

    let mut spans: Vec<Line> = vec![];
    if let Some(date_division) = date_division {
        spans.push(Line::from(date_division));
    }
    if let Some(unread_messages_division) = unread_messages_division {
        spans.push(Line::from(unread_messages_division));
    }

    // prepend quote if any
    let quote_text = msg
        .quote
        .as_ref()
        .and_then(|quote| displayed_quote(names, quote));
    if let Some(quote_text) = quote_text.as_ref() {
        let quote_prefix = format!("{prefix}> ");
        let quote_wrap_opts = textwrap::Options::new(width.saturating_sub(2))
            .initial_indent(&quote_prefix)
            .subsequent_indent(&quote_prefix);
        let quote_style = Style::default().fg(Color::Rgb(150, 150, 150));
        spans.extend(
            textwrap::wrap(quote_text, quote_wrap_opts)
                .into_iter()
                .enumerate()
                .map(|(idx, line)| {
                    let res = if idx == 0 {
                        vec![
                            receipt.clone(),
                            time.clone(),
                            from.clone(),
                            delimiter.clone(),
                            Span::styled(
                                line.strip_prefix(prefix).unwrap().to_owned(),
                                quote_style,
                            ),
                        ]
                    } else {
                        vec![Span::styled(line.into_owned(), quote_style)]
                    };
                    Line::from(res)
                }),
        );
    }

    let add_time = quote_text.is_none();
    let message_style = if msg.deleted {
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC)
    } else if colored_messages {
        Style::default().fg(from_color)
    } else {
        Style::default()
    };

    const DELIMITER_WIDTH: usize = 2;
    let first_line_prefix = " ".repeat(prefix.len() + from_width + DELIMITER_WIDTH);
    let wrap_opts = textwrap::Options::new(width)
        .initial_indent(if add_time { &first_line_prefix } else { prefix })
        .subsequent_indent(prefix);
    let mut wrapped_text = textwrap::wrap(&text, &wrap_opts).into_iter();

    if add_time && let Some(first_line) = wrapped_text.next() {
        let line = first_line
            .strip_prefix(&first_line_prefix)
            .expect("logic error")
            .to_owned();
        spans.push(Line::from(vec![
            receipt,
            time,
            from,
            delimiter,
            Span::styled(line, message_style),
        ]));
    }
    spans.extend(
        wrapped_text.map(|line| Line::from(Span::styled(line.into_owned(), message_style))),
    );

    if let Some(reason) = msg.send_failed.as_deref() {
        let error = format!("[Could not send: {reason}]");
        let error_style = Style::default().fg(Color::Red);
        spans.extend(
            textwrap::wrap(&error, &wrap_opts)
                .into_iter()
                .map(|line| Span::styled(line.into_owned(), error_style).into()),
        );
    }

    if spans.len() > height {
        // span is too big to be shown fully
        spans.resize(height - 1, Line::from(""));
        spans.push(Line::from(format!("{prefix}[...]")));
    }
    Some(spans)
}

fn replace_mentions(msg: &Message, names: &NameResolver, text: String) -> String {
    if msg.body_ranges.is_empty() {
        return text;
    }

    let ac = aho_corasick::AhoCorasickBuilder::new()
        .build(std::iter::repeat_n("￼", msg.body_ranges.len())) // TODO: cache
        .expect("failed to build obj replacer");
    let mut buf = String::with_capacity(text.len());
    let mut ranges = msg.body_ranges.iter();
    ac.replace_all_with(&text, &mut buf, |_, _, dst| {
        // TODO: check ranges?
        for range in &mut ranges {
            let (name, _color) = match range.value {
                AssociatedValue::MentionUuid(id) => names.resolve(id),
                AssociatedValue::Style(_) => continue, // not supported yet
            };
            dst.push('@');
            dst.push_str(&name);
            return true;
        }
        false
    });

    buf
}

fn display_date_line(
    msg_timestamp: u64,
    previous_msg_timestamp: Option<u64>,
    width: usize,
) -> Option<String> {
    let local_time = utc_timestamp_msec_to_local(msg_timestamp);
    let current_msg_day = local_time.num_days_from_ce();
    let previous_msg_day =
        previous_msg_timestamp.map(|t| utc_timestamp_msec_to_local(t).num_days_from_ce());

    if Some(current_msg_day) != previous_msg_day {
        let date = format!("{:=^width$}", local_time.format(" %A, %x "));
        Some(date)
    } else {
        None
    }
}

fn add_attachments(msg: &Message, out: &mut String) {
    for attachment in &msg.attachments {
        if !out.is_empty() {
            out.push('\n');
        }
        if attachment.content_type.starts_with("audio/") {
            out.push_str("[Voice Note] ");
        }
        out.push_str(&format!("<file://{}>", attachment.filename.display()));
    }
    if msg.attachment_downloads.failed > 0 {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "<failed to download attachments ({})>",
            msg.attachment_downloads.failed
        ));
    }
    if msg.attachment_downloads.pending > 0 {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "<downloading attachments ({})...>",
            msg.attachment_downloads.pending
        ));
    }
}

fn add_link_previews(msg: &Message, out: &mut String) {
    for preview in &msg.link_previews {
        if preview.is_empty() {
            continue;
        }
        if let Some(title) = &preview.title {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("[preview title] ");
            out.push_str(&strip_ansi_escapes::strip_str(title));
        }
        if let Some(desc) = &preview.description {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("[preview desc] ");
            out.push_str(&strip_ansi_escapes::strip_str(desc));
        }
        if let Some(url) = &preview.url {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("[preview url] ");
            out.push_str(&strip_ansi_escapes::strip_str(url));
        }
    }
}

fn add_reactions(msg: &Message, replace_emoji_with_names: bool, out: &mut dyn fmt::Write) {
    if msg.reactions.is_empty() {
        return;
    }
    let reactions = msg.reactions.iter().map(|(_, emoji)| emoji.as_str());
    let res = if replace_emoji_with_names {
        let names = reactions.map(|emoji| emojis::get(emoji).map_or(emoji, |e| e.name()));
        write!(out, " [{}]", names.format(", "))
    } else {
        write!(out, " [{}]", reactions.format(""))
    };
    res.expect("formatting reactions failed");
}

fn add_edited(msg: &Message, out: &mut dyn fmt::Write) {
    if msg.edited {
        write!(out, " [edited]").expect("formatting edited failed")
    }
}

fn format_duration_short(seconds: u64) -> String {
    if seconds >= 604800 {
        format!("{}w", seconds / 604800)
    } else if seconds >= 86400 {
        format!("{}d", seconds / 86400)
    } else if seconds >= 3600 {
        format!("{}h", seconds / 3600)
    } else if seconds >= 60 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn add_expire_countdown(msg: &Message, out: &mut dyn fmt::Write) {
    if msg.expire_timer.is_some_and(|t| t > 0) {
        if let Some(expires_at) = msg.expires_at {
            let now_ms = crate::util::utc_now_timestamp_msec();
            if now_ms < expires_at {
                let remaining_secs = (expires_at - now_ms) / 1000;
                write!(out, " [{}]", format_duration_short(remaining_secs))
            } else {
                write!(out, " [expired]")
            }
            .expect("formatting countdown failed");
        } else {
            write!(out, " [pending]").expect("formatting countdown failed");
        }
    }
}

fn help_commands<'a>() -> Vec<Line<'a>> {
    let commands = <Command as strum::IntoEnumIterator>::iter()
        .map(|cmd| {
            (
                strum::EnumProperty::get_str(&cmd, "usage")
                    .unwrap_or(&cmd.to_string())
                    .to_string(),
                strum::EnumProperty::get_str(&cmd, "desc")
                    .unwrap_or("Undocumented")
                    .to_string(),
            )
        })
        .collect_vec();
    let usage_len = commands.iter().map(|inf| inf.0.len()).max().unwrap_or(0);
    let commands = commands
        .iter()
        .map(|inf| Line::raw(format!("{: <usage_len$}   {}", inf.0, inf.1)));
    let mut v = vec![
        Line::styled("Commands", Style::default().add_modifier(Modifier::BOLD)),
        Line::default(),
    ];
    v.extend(commands);
    v
}

fn bindings(app: &App) -> Vec<Line<'_>> {
    [
        WindowMode::Normal,
        WindowMode::Anywhere,
        WindowMode::Help,
        WindowMode::ChannelModal,
        WindowMode::Multiline,
        WindowMode::MessageSelected,
    ]
    .iter()
    .map(|mode| bindings_mode(app, mode))
    .concat()
}

fn bindings_mode<'a>(app: &App, mode: &WindowMode) -> Vec<Line<'a>> {
    let bindings = if let Some(kb) = app.mode_keybindings.get(mode) {
        kb.iter()
            .map(|(kc, cmd)| {
                (
                    kc.to_string(),
                    cmd.to_string(),
                    strum::EnumProperty::get_str(cmd, "desc")
                        .unwrap_or("Undocumented")
                        .to_string(),
                )
            })
            .sorted()
            .collect_vec()
    } else {
        Vec::default()
    };
    let kc_len = bindings.iter().map(|inf| inf.0.len()).max().unwrap_or(0);
    let cmd_len = bindings.iter().map(|inf| inf.1.len()).max().unwrap_or(0);
    let bindings = bindings.iter().map(|inf| {
        Line::raw(format!(
            "{: <kc_len$}  {: <cmd_len$}  {}",
            inf.0, inf.1, inf.2
        ))
    });
    let mut v = vec![
        Line::default(),
        Line::styled(
            format!("Bindings for {mode} mode"),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Line::default(),
    ];
    v.extend(bindings);
    v
}

fn help_indicators<'a>() -> Vec<Line<'a>> {
    let indicators: &[(&str, &str)] = &[
        ("(N)", "N unread messages in channel"),
        ("[M]", "Channel is muted (notifications silenced)"),
        ("[T]", "Someone is typing in channel"),
        ("○", "Message sent"),
        ("◉", "Message delivered"),
        ("●", "Message read"),
    ];
    let label_len = indicators.iter().map(|i| i.0.len()).max().unwrap_or(0);
    let mut v = vec![
        Line::default(),
        Line::styled("Indicators", Style::default().add_modifier(Modifier::BOLD)),
        Line::default(),
    ];
    v.extend(
        indicators
            .iter()
            .map(|i| Line::raw(format!("{: <label_len$}   {}", i.0, i.1))),
    );
    v
}

fn draw_help(f: &mut Frame, app: &mut App, area: Rect) {
    let mut command_bindings = help_commands();
    command_bindings.extend(help_indicators());
    command_bindings.extend(bindings(app));
    let command_bindings = Paragraph::new(Text::from(command_bindings))
        .block(Block::bordered().title("Available commands and configured shortcuts"))
        .scroll(app.help_scroll);
    f.render_widget(command_bindings, area);
}

fn displayed_quote(names: &NameResolver, quote: &Message) -> Option<String> {
    let (name, _) = names.resolve(quote.from_id);
    let text = format!("({}) {}", name, quote.message.as_ref()?);
    Some(replace_mentions(quote, names, text))
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

#[cfg(test)]
mod tests {
    use crate::data::{AssociatedValue, BodyRange, LinkPreview};
    use crate::signal::Attachment;

    use super::*;

    const USER_ID: Uuid = Uuid::nil();

    // formatting test options
    const PREFIX: &str = "                  ";
    const WIDTH: usize = 60;
    const HEIGHT: usize = 10;

    fn test_attachment() -> Attachment {
        Attachment {
            id: "2022-01-16T11:59:58.405665+00:00".to_string(),
            content_type: "image/jpeg".into(),
            filename: "/tmp/gurk/signal-2022-01-16T11:59:58.405665+00:00.jpg".into(),
            size: 238987,
        }
    }

    fn test_voice_note() -> Attachment {
        Attachment {
            id: "2022-01-16T12:00:00.000000+00:00".to_string(),
            content_type: "audio/aac".into(),
            filename: "/tmp/gurk/signal-2022-01-16T12:00:00.000000+00:00.aac".into(),
            size: 12345,
        }
    }

    fn test_link_preview() -> LinkPreview {
        LinkPreview {
            url: Some("https://x.co/a".into()),
            title: Some("Example Article".into()),
            description: Some("A short description".into()),
        }
    }

    fn name_resolver() -> NameResolver<'static> {
        NameResolver::single_user(USER_ID, "boxdot".to_string(), Color::Green)
    }

    fn test_message() -> Message {
        Message {
            from_id: USER_ID,
            message: None,
            arrived_at: 1642334397421,
            quote: None,
            attachments: Default::default(),
            reactions: Default::default(),
            receipt: Receipt::Sent,
            body_ranges: Default::default(),
            send_failed: Default::default(),
            attachment_downloads: Default::default(),
            edit: Default::default(),
            edited: Default::default(),
            deleted: Default::default(),
            expire_timer: None,
            expires_at: None,
            link_previews: Default::default(),
        }
    }

    #[test]
    fn test_display_attachment_only_message() {
        let names = name_resolver();
        let msg = Message {
            attachments: vec![test_attachment()],
            ..test_message()
        };
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            ShowReceipt::Never,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![
            Line::from(vec![
                Span::styled("", Style::default().fg(Color::Yellow)),
                Span::styled(
                    display_time(msg.arrived_at),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("boxdot", Style::default().fg(Color::Green)),
                Span::raw(": "),
                Span::raw("<file:///tmp/gurk/signal-2022-01-"),
            ]),
            Line::from(vec![Span::raw(
                "                  16T11:59:58.405665+00:00.jpg>",
            )]),
        ]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_text_and_attachment_message() {
        let names = name_resolver();
        let msg = Message {
            message: Some("Hello, World!".into()),
            attachments: vec![test_attachment()],
            ..test_message()
        };
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            ShowReceipt::Never,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![
            Line::from(vec![
                Span::styled("", Style::default().fg(Color::Yellow)),
                Span::styled(
                    display_time(msg.arrived_at),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("boxdot", Style::default().fg(Color::Green)),
                Span::raw(": "),
                Span::raw("Hello, World!"),
            ]),
            Line::from(vec![Span::raw(
                "                  <file:///tmp/gurk/signal-2022-01-",
            )]),
            Line::from(vec![Span::raw(
                "                  16T11:59:58.405665+00:00.jpg>",
            )]),
        ]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_voice_note_message() {
        let names = name_resolver();
        let msg = Message {
            attachments: vec![test_voice_note()],
            ..test_message()
        };
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            ShowReceipt::Never,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![
            Line::from(vec![
                Span::styled("", Style::default().fg(Color::Yellow)),
                Span::styled(
                    display_time(msg.arrived_at),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("boxdot", Style::default().fg(Color::Green)),
                Span::raw(": "),
                Span::raw("[Voice Note] <file:///"),
            ]),
            Line::from(vec![Span::raw(
                "                  tmp/gurk/signal-2022-01-",
            )]),
            Line::from(vec![Span::raw(
                "                  16T12:00:00.000000+00:00.aac>",
            )]),
        ]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_link_preview_only_message() {
        let names = name_resolver();
        let msg = Message {
            link_previews: vec![test_link_preview()],
            ..test_message()
        };
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            ShowReceipt::Never,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![
            Line::from(vec![
                Span::styled("", Style::default().fg(Color::Yellow)),
                Span::styled(
                    display_time(msg.arrived_at),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("boxdot", Style::default().fg(Color::Green)),
                Span::raw(": "),
                Span::raw("[preview title] Example Article"),
            ]),
            Line::from(vec![Span::raw(
                "                  [preview desc] A short description",
            )]),
            Line::from(vec![Span::raw(
                "                  [preview url] https://x.co/a",
            )]),
        ]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_text_and_link_preview_message() {
        let names = name_resolver();
        let msg = Message {
            message: Some("Check this out".into()),
            link_previews: vec![test_link_preview()],
            ..test_message()
        };
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            ShowReceipt::Never,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![
            Line::from(vec![
                Span::styled("", Style::default().fg(Color::Yellow)),
                Span::styled(
                    display_time(msg.arrived_at),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("boxdot", Style::default().fg(Color::Green)),
                Span::raw(": "),
                Span::raw("Check this out"),
            ]),
            Line::from(vec![Span::raw(
                "                  [preview title] Example Article",
            )]),
            Line::from(vec![Span::raw(
                "                  [preview desc] A short description",
            )]),
            Line::from(vec![Span::raw(
                "                  [preview url] https://x.co/a",
            )]),
        ]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_message_with_emoji_names() {
        let names = name_resolver();
        let msg = Message {
            message: Some("👍".into()),
            reactions: vec![(USER_ID, "🔥".into()), (USER_ID, "❤️".into())],
            ..test_message()
        };
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            ShowReceipt::Never,
            None,
            None,
            false,
            true,
        );

        let expected = ListItem::new(Text::from(vec![Line::from(vec![
            Span::styled("", Style::default().fg(Color::Yellow)),
            Span::styled(
                display_time(msg.arrived_at),
                Style::default().fg(Color::Yellow),
            ),
            Span::styled("boxdot", Style::default().fg(Color::Green)),
            Span::raw(": "),
            Span::raw("[thumbs up] [fire, red heart]"),
        ])]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_sent_receipt() {
        let names = name_resolver();
        let msg = Message {
            message: Some("Hello, World!".into()),
            receipt: Receipt::Sent,
            ..test_message()
        };
        let show_receipt = ShowReceipt::from_msg(&msg, USER_ID, true);
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            show_receipt,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![Line::from(vec![
            Span::styled("○ ", Style::default().fg(Color::Yellow)),
            Span::styled(
                display_time(msg.arrived_at),
                Style::default().fg(Color::Yellow),
            ),
            Span::styled("boxdot", Style::default().fg(Color::Green)),
            Span::raw(": "),
            Span::raw("Hello, World!"),
        ])]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_received_receipt() {
        let names = name_resolver();
        let msg = Message {
            message: Some("Hello, World!".into()),
            receipt: Receipt::Delivered,
            ..test_message()
        };
        let show_receipt = ShowReceipt::from_msg(&msg, USER_ID, true);
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            show_receipt,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![Line::from(vec![
            Span::styled("◉ ", Style::default().fg(Color::Yellow)),
            Span::styled(
                display_time(msg.arrived_at),
                Style::default().fg(Color::Yellow),
            ),
            Span::styled("boxdot", Style::default().fg(Color::Green)),
            Span::raw(": "),
            Span::raw("Hello, World!"),
        ])]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_delivered_receipt() {
        let names = name_resolver();
        let msg = Message {
            message: Some("Hello, World!".into()),
            receipt: Receipt::Read,
            ..test_message()
        };
        let show_receipt = ShowReceipt::from_msg(&msg, USER_ID, true);
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            show_receipt,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![Line::from(vec![
            Span::styled("● ", Style::default().fg(Color::Yellow)),
            Span::styled(
                display_time(msg.arrived_at),
                Style::default().fg(Color::Yellow),
            ),
            Span::styled("boxdot", Style::default().fg(Color::Green)),
            Span::raw(": "),
            Span::raw("Hello, World!"),
        ])]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_show_receipts_disabled() {
        let names = name_resolver();
        let msg = Message {
            message: Some("Hello, World!".into()),
            receipt: Receipt::Read,
            ..test_message()
        };
        let show_receipt = ShowReceipt::from_msg(&msg, USER_ID, false);
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            show_receipt,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![Line::from(vec![
            Span::styled("", Style::default().fg(Color::Yellow)),
            Span::styled(
                display_time(msg.arrived_at),
                Style::default().fg(Color::Yellow),
            ),
            Span::styled("boxdot", Style::default().fg(Color::Green)),
            Span::raw(": "),
            Span::raw("Hello, World!"),
        ])]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_receipts_for_incoming_message() {
        let user_id = Uuid::from_u128(1);
        let names = NameResolver::single_user(user_id, "boxdot".to_string(), Color::Green);
        let msg = Message {
            from_id: user_id,
            message: Some("Hello, World!".into()),
            receipt: Receipt::Read,
            ..test_message()
        };
        let show_receipt = ShowReceipt::from_msg(&msg, USER_ID, true);
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            show_receipt,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![Line::from(vec![
            Span::styled("  ", Style::default().fg(Color::Yellow)),
            Span::styled(
                display_time(msg.arrived_at),
                Style::default().fg(Color::Yellow),
            ),
            Span::styled("boxdot", Style::default().fg(Color::Green)),
            Span::raw(": "),
            Span::raw("Hello, World!"),
        ])]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_mention() {
        let user_id = Uuid::from_u128(1);
        let names = NameResolver::single_user(user_id, "boxdot".to_string(), Color::Green);
        let msg = Message {
            from_id: user_id,
            message: Some("Mention ￼  and even more ￼ . End".into()),
            receipt: Receipt::Read,
            body_ranges: vec![
                BodyRange {
                    start: 8,
                    end: 9,
                    value: AssociatedValue::MentionUuid(user_id),
                },
                BodyRange {
                    start: 25,
                    end: 26,
                    value: AssociatedValue::MentionUuid(user_id),
                },
            ],
            ..test_message()
        };
        let show_receipt = ShowReceipt::from_msg(&msg, USER_ID, true);
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            show_receipt,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![
            Line::from(vec![
                Span::styled("  ", Style::default().fg(Color::Yellow)),
                Span::styled(
                    display_time(msg.arrived_at),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("boxdot", Style::default().fg(Color::Green)),
                Span::raw(": "),
                Span::raw("Mention @boxdot  and even more"),
            ]),
            Line::from(vec![Span::raw("                  @boxdot . End")]),
        ]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_long_message_wraps() {
        let names = name_resolver();
        let msg = Message {
            message: Some(
                "This is a very long message that should wrap across multiple lines in the display"
                    .into(),
            ),
            ..test_message()
        };
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            ShowReceipt::Never,
            None,
            None,
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![
            Line::from(vec![
                Span::styled("", Style::default().fg(Color::Yellow)),
                Span::styled(
                    display_time(msg.arrived_at),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("boxdot", Style::default().fg(Color::Green)),
                Span::raw(": "),
                Span::raw("This is a very long message that"),
            ]),
            Line::from(vec![Span::raw(
                "                  should wrap across multiple lines in the",
            )]),
            Line::from(vec![Span::raw("                  display")]),
        ]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_display_unread_messages_division() {
        let names = name_resolver();
        let msg = Message {
            message: Some("Hello, World!".into()),
            ..test_message()
        };
        let division = "--new messages--".to_owned();
        let rendered = display_message(
            &names,
            &msg,
            PREFIX,
            WIDTH,
            HEIGHT,
            ShowReceipt::Never,
            None,
            Some(division.clone()),
            false,
            false,
        );

        let expected = ListItem::new(Text::from(vec![
            Line::from(division),
            Line::from(vec![
                Span::styled("", Style::default().fg(Color::Yellow)),
                Span::styled(
                    display_time(msg.arrived_at),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("boxdot", Style::default().fg(Color::Green)),
                Span::raw(": "),
                Span::raw("Hello, World!"),
            ]),
        ]));
        assert_eq!(rendered, Some(expected));
    }

    #[test]
    fn test_out_of_range_timestamp_does_not_panic() {
        assert_eq!(display_time(u64::MAX), display_time(0));
        assert!(display_date_line(u64::MAX, Some(0), WIDTH).is_none());
        assert!(display_date_line(u64::MAX, None, WIDTH).is_some());
    }
}

#[cfg(test)]
mod image_tests {
    use image::{Rgb, RgbImage};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui_image::picker::Picker;

    use crate::app::tests::test_app;
    use crate::event::Event;
    use crate::signal::Attachment;

    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn test_inline_image_below_message_text() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path().join("photo.png");
        RgbImage::from_pixel(400, 200, Rgb([255, 0, 0]))
            .save(&path)
            .unwrap();

        let (mut app, mut events, _sent_messages) = test_app().await;
        app.set_image_picker(Picker::halfblocks());
        let channel_id = app.channels().first().unwrap().id;
        let message = Message {
            attachments: vec![Attachment {
                id: "1".to_string(),
                content_type: "image/png".to_string(),
                filename: path.clone(),
                size: 42,
            }],
            ..Message::new(app.user_id, Some("look".to_string()), [], 1000, Vec::new())
        };
        app.store_message(channel_id, message);

        let row_text = |buffer: &ratatui::buffer::Buffer, y: u16| {
            (0..100)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        let find_row = |buffer: &ratatui::buffer::Buffer, text: &str| {
            (0..30).find(|&y| row_text(buffer, y).contains(text))
        };

        // the rows of the image are reserved before it is loaded, so the layout does not jump
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let path_row = find_row(&buffer, "photo.png").expect("attachment path shown");
        assert_eq!(find_row(&buffer, "loading image"), Some(path_row + 1));

        assert!(matches!(events.recv().await, Some(Event::ImageLoaded)));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let red = Color::Rgb(255, 0, 0);
        assert_eq!(find_row(&buffer, "photo.png"), Some(path_row), "no jump");
        let red_cells: Vec<(u16, u16)> = (0..30)
            .flat_map(|y| (0..100).map(move |x| (x, y)))
            .filter(|&(x, y)| buffer[(x, y)].bg == red)
            .collect();

        // 400x200px with a 10x20px font: 40x10 cells, exactly the 10 lines limit
        assert_eq!(red_cells.len(), 40 * 10);
        let (left, top) = red_cells[0];
        assert_eq!(top, path_row + 1, "image starts right below the text");
        // aligned with the text of the message, after the time and receipt prefix
        // (the path may wrap, e.g. with long temp dirs on macOS)
        let link_row = find_row(&buffer, "<file://").unwrap();
        let text_column = (0..100)
            .find(|&x| buffer[(x, link_row)].symbol() == "<")
            .unwrap();
        assert_eq!(left, text_column);
        let input_row = find_row(&buffer, "Input").unwrap();
        assert!(top + 10 < input_row, "image above the input box");
    }
}
