use clap::Parser;
use cursive::align::HAlign;
use cursive::event::{Event, Key};
use cursive::theme::{BorderStyle, Palette, Theme};
use cursive::view::{Nameable, Resizable, Scrollable};
use cursive::views::{
    Button, Dialog, DummyView, EditView, LinearLayout, OnEventView, SelectView, TextView,
};
use cursive::{CbSink, Cursive};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use stsl::config::{
    BorderStyleConfig, Config, DEFAULT_THEME_NAME, TitleAlignConfig, load_config, persist_theme,
};
use stsl::kitten_themes::{
    self, KittyThemeEntry, ThemeFilter, ThemeSource, discover_themes, fetch_theme_conf,
    filter_themes, refresh_kitten_cache,
};
use stsl::masked_input::MaskedInput;

#[derive(Parser)]
#[command(version, author, about = "TUI authentication interface for stsl")]
struct Options {
    /// Target user for PAM authentication.
    #[arg(short, long)]
    user: String,

    /// Optional path to configuration file.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Override the starting kitten theme name.
    #[arg(long)]
    theme: Option<String>,

    /// Optional marker file written only after PAM authentication succeeds.
    #[arg(long)]
    unlock_file: Option<PathBuf>,
}

enum PreviewRequest {
    Apply {
        entry: KittyThemeEntry,
        cache_age: i32,
        report_status: bool,
    },
    Shutdown,
}

const THEME_NOTICE_DURATION: Duration = Duration::from_secs(3);

struct AppState {
    cfg: Config,
    config_path: Option<PathBuf>,
    user: String,
    themes: Vec<KittyThemeEntry>,
    active_theme: String,
    failed_attempts: usize,
    auth_in_flight: bool,
    unlocked: bool,
    unlock_file: Option<PathBuf>,
    theme_notice_gen: Arc<AtomicU64>,
    preview_tx: Sender<PreviewRequest>,
}

type SharedState = Arc<Mutex<AppState>>;

fn show_theme_notice_via_sink(
    cb_sink: &CbSink,
    notice_gen: &Arc<AtomicU64>,
    text: String,
) {
    let my_gen = notice_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let _ = cb_sink.send(Box::new(move |s| {
        s.call_on_name("theme_notice", |v: &mut TextView| {
            v.set_content(text);
        });
    }));

    let cb_clear = cb_sink.clone();
    let gen_clear = Arc::clone(notice_gen);
    thread::spawn(move || {
        thread::sleep(THEME_NOTICE_DURATION);
        if gen_clear.load(Ordering::SeqCst) == my_gen {
            let _ = cb_clear.send(Box::new(|s| {
                s.call_on_name("theme_notice", |v: &mut TextView| {
                    v.set_content("");
                });
            }));
        }
    });
}

fn show_theme_notice(s: &mut Cursive, notice_gen: &Arc<AtomicU64>, text: &str) {
    let my_gen = notice_gen.fetch_add(1, Ordering::SeqCst) + 1;
    s.call_on_name("theme_notice", |v: &mut TextView| {
        v.set_content(text);
    });

    let cb_clear = s.cb_sink().clone();
    let gen_clear = Arc::clone(notice_gen);
    thread::spawn(move || {
        thread::sleep(THEME_NOTICE_DURATION);
        if gen_clear.load(Ordering::SeqCst) == my_gen {
            let _ = cb_clear.send(Box::new(|s| {
                s.call_on_name("theme_notice", |v: &mut TextView| {
                    v.set_content("");
                });
            }));
        }
    });
}

fn set_auth_status(s: &mut Cursive, text: &str) {
    s.call_on_name("auth_status", |v: &mut TextView| {
        v.set_content(text);
    });
}

fn spawn_preview_worker(cb_sink: CbSink, notice_gen: Arc<AtomicU64>) -> Sender<PreviewRequest> {
    let (tx, rx) = mpsc::channel::<PreviewRequest>();
    let kitty_listen_on = std::env::var("KITTY_LISTEN_ON").ok();

    thread::spawn(move || {
        let mut cache: HashMap<String, String> = HashMap::new();

        while let Ok(first) = rx.recv() {
            // Coalesce queued requests so rapid Up/Down scrolling previews only the latest item.
            let mut latest = first;
            while let Ok(next) = rx.try_recv() {
                latest = next;
                if matches!(latest, PreviewRequest::Shutdown) {
                    return;
                }
            }

            let PreviewRequest::Apply {
                entry,
                cache_age,
                report_status,
            } = latest
            else {
                return;
            };

            let conf = if entry.source == ThemeSource::Default {
                Ok(String::new())
            } else if let Some(cached) = cache.get(&entry.name) {
                Ok(cached.clone())
            } else {
                match fetch_theme_conf(&entry, cache_age) {
                    Ok(content) => {
                        cache.insert(entry.name.clone(), content.clone());
                        Ok(content)
                    }
                    Err(err) => Err(err),
                }
            };

            let apply_res = conf.and_then(|c| {
                kitten_themes::apply_theme(&entry.name, &c, kitty_listen_on.as_deref())
            });

            match apply_res {
                Ok(()) if report_status => {
                    show_theme_notice_via_sink(
                        &cb_sink,
                        &notice_gen,
                        format!("Theme: {}", entry.name),
                    );
                }
                Err(err) => {
                    show_theme_notice_via_sink(
                        &cb_sink,
                        &notice_gen,
                        format!("Theme error: {err}"),
                    );
                }
                _ => {}
            }
        }
    });

    tx
}

fn find_theme_entry(themes: &[KittyThemeEntry], name: &str) -> KittyThemeEntry {
    themes
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(name))
        .cloned()
        .unwrap_or_else(|| KittyThemeEntry {
            name: name.to_string(),
            is_dark: None,
            source: if name.eq_ignore_ascii_case(DEFAULT_THEME_NAME) {
                ThemeSource::Default
            } else {
                ThemeSource::KittenCache
            },
        })
}

fn request_preview(state: &AppState, theme_name: &str, report_status: bool) {
    let entry = find_theme_entry(&state.themes, theme_name);
    let _ = state.preview_tx.send(PreviewRequest::Apply {
        entry,
        cache_age: state.cfg.kitty.cache_age,
        report_status,
    });
}

fn try_login(s: &mut Cursive, state: &SharedState, pw: &str) {
    let (user, pam_service, error_message, show_attempts, cb_sink) = {
        let mut st = state.lock().unwrap();
        if st.auth_in_flight {
            return;
        }
        st.auth_in_flight = true;
        (
            st.user.clone(),
            st.cfg.auth.pam_service.clone(),
            st.cfg.auth.error_message.clone(),
            st.cfg.auth.show_attempts,
            s.cb_sink().clone(),
        )
    };

    s.call_on_name("pw", |v: &mut MaskedInput| v.clear());
    set_auth_status(s, "Authenticating...");

    let password = pw.to_string();
    let state_bg = Arc::clone(state);

    thread::spawn(move || {
        let outcome = match pam_client2::Context::new(
            &pam_service,
            Some(&user),
            pam_client2::conv_mock::Conversation::with_credentials(&user, &password),
        ) {
            Ok(mut ctx) => ctx.authenticate(pam_client2::Flag::NONE),
            Err(err) => Err(err),
        };

        let _ = cb_sink.send(Box::new(move |s| {
            let mut st = state_bg.lock().unwrap();
            st.auth_in_flight = false;

            match outcome {
                Ok(()) => {
                    st.unlocked = true;
                    let unlock_file = st.unlock_file.clone();
                    drop(st);
                    if let Some(path) = unlock_file {
                        let _ = std::fs::write(&path, "ok");
                    }
                    s.quit();
                }
                Err(err) => {
                    st.failed_attempts += 1;
                    let attempts = st.failed_attempts;
                    drop(st);

                    if err.code() == pam_client2::ErrorCode::AUTH_ERR {
                        if !error_message.is_empty() {
                            let msg = if show_attempts {
                                format!("{error_message} (attempts: {attempts})")
                            } else {
                                error_message
                            };
                            set_auth_status(s, &msg);
                        } else {
                            set_auth_status(s, "");
                        }
                    } else {
                        set_auth_status(
                            s,
                            &format!(
                                "PAM error ({pam_service}): {err} — check [auth].pam_service"
                            ),
                        );
                    }
                }
            }
        }));
    });
}

fn cycle_theme(state: &SharedState) {
    let next_name = {
        let mut st = state.lock().unwrap();
        if st.themes.is_empty() {
            return;
        }
        let cur_idx = st
            .themes
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(&st.active_theme))
            .unwrap_or(0);
        let next_idx = (cur_idx + 1) % st.themes.len();
        let next = st.themes[next_idx].name.clone();
        st.active_theme = next.clone();
        next
    };

    let st = state.lock().unwrap();
    request_preview(&st, &next_name, true);
}

fn repopulate_picker(
    s: &mut Cursive,
    themes: &[KittyThemeEntry],
    query: &str,
    filter: ThemeFilter,
    selected_name: Option<&str>,
) {
    let matches = filter_themes(themes, query, filter);
    let count = matches.len();
    let target_idx = selected_name
        .and_then(|name| matches.iter().position(|t| t.name.eq_ignore_ascii_case(name)))
        .unwrap_or(0);

    s.call_on_name("theme_list", |list: &mut SelectView<String>| {
        list.clear();
        for entry in &matches {
            let tag = match entry.is_dark {
                Some(true) => " [dark]",
                Some(false) => " [light]",
                None => "",
            };
            list.add_item(format!("{}{}", entry.name, tag), entry.name.clone());
        }
        if !matches.is_empty() {
            list.set_selection(target_idx);
        }
    });

    s.call_on_name("picker_count", |v: &mut TextView| {
        let label = if count == 1 {
            "1 theme".to_string()
        } else {
            format!("{count} themes")
        };
        v.set_content(label);
    });
}

fn move_picker_selection(s: &mut Cursive, delta: isize) {
    let mut selected = None;
    s.call_on_name("theme_list", |list: &mut SelectView<String>| {
        let len = list.len();
        if len > 0 {
            let cur = list.selected_id().unwrap_or(0) as isize;
            let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
            list.set_selection(next);
            selected = list.selection().map(|v| (*v).clone());
        }
    });
    if let Some(name) = selected
        && let Some(st) = s.user_data::<SharedState>().cloned()
    {
        let guard = st.lock().unwrap();
        request_preview(&guard, &name, false);
    }
}

fn open_theme_picker(s: &mut Cursive, state: &SharedState) {
    if s.find_name::<SelectView<String>>("theme_list").is_some() {
        return;
    }

    let initial_theme = state.lock().unwrap().active_theme.clone();
    let filter = Arc::new(Mutex::new(ThemeFilter::All));
    let query = Arc::new(Mutex::new(String::new()));

    let state_on_select = Arc::clone(state);
    let select_view = SelectView::<String>::new()
        .on_select(move |_s, theme_name| {
            let st = state_on_select.lock().unwrap();
            request_preview(&st, theme_name, false);
        })
        .on_submit({
            let state_submit = Arc::clone(state);
            move |s, theme_name: &String| {
                let chosen = theme_name.clone();
                let notice_gen = {
                    let mut st = state_submit.lock().unwrap();
                    st.active_theme = chosen.clone();
                    request_preview(&st, &chosen, false);
                    Arc::clone(&st.theme_notice_gen)
                };
                s.pop_layer();
                show_theme_notice(s, &notice_gen, &format!("Theme: {chosen}"));
                let _ = s.focus_name("pw");
            }
        })
        .with_name("theme_list");

    let list_with_vim_keys = OnEventView::new(select_view)
        .on_event(Event::Char('j'), |s| move_picker_selection(s, 1))
        .on_event(Event::Char('k'), |s| move_picker_selection(s, -1));

    let search_input = EditView::new()
        .on_edit({
            let state_edit = Arc::clone(state);
            let filter_edit = Arc::clone(&filter);
            let query_edit = Arc::clone(&query);
            move |s, text, _cursor| {
                *query_edit.lock().unwrap() = text.to_string();
                let cur_filter = *filter_edit.lock().unwrap();
                let (themes, cur_active) = {
                    let st = state_edit.lock().unwrap();
                    (st.themes.clone(), st.active_theme.clone())
                };
                repopulate_picker(s, &themes, text, cur_filter, Some(&cur_active));
            }
        })
        .on_submit({
            let state_search_submit = Arc::clone(state);
            move |s, _| {
                let _ = s.focus_name("theme_list");
                let selected = s
                    .call_on_name("theme_list", |list: &mut SelectView<String>| {
                        list.selection().map(|v| (*v).clone())
                    })
                    .flatten();
                if let Some(name) = selected {
                    let st = state_search_submit.lock().unwrap();
                    request_preview(&st, &name, false);
                }
            }
        })
        .with_name("picker_search")
        .min_width(24);

    let filter_btn = Button::new(format!("Filter: {}", filter.lock().unwrap().label()), {
        let state_filter = Arc::clone(state);
        let filter_btn_state = Arc::clone(&filter);
        let query_filter = Arc::clone(&query);
        move |s| {
            let next_filter = {
                let mut f = filter_btn_state.lock().unwrap();
                *f = f.next();
                *f
            };
            s.call_on_name("picker_filter_btn", |b: &mut Button| {
                b.set_label(format!("Filter: {}", next_filter.label()));
            });
            let q = query_filter.lock().unwrap().clone();
            let (themes, cur_active) = {
                let st = state_filter.lock().unwrap();
                (st.themes.clone(), st.active_theme.clone())
            };
            repopulate_picker(s, &themes, &q, next_filter, Some(&cur_active));
        }
    })
    .with_name("picker_filter_btn");

    let header = LinearLayout::horizontal()
        .child(TextView::new("Search: "))
        .child(search_input)
        .child(DummyView.fixed_width(2))
        .child(filter_btn);

    let list_scroll = list_with_vim_keys
        .scrollable()
        .max_height(14)
        .min_width(44);

    let body = LinearLayout::vertical()
        .child(header)
        .child(DummyView.fixed_height(1))
        .child(list_scroll)
        .child(DummyView.fixed_height(1))
        .child(
            LinearLayout::horizontal()
                .child(TextView::new("").with_name("picker_count"))
                .child(DummyView.fixed_width(2))
                .child(TextView::new("Ctrl+F: search  j/k or Arrows: preview  Esc: cancel")),
        );

    let state_apply = Arc::clone(state);
    let state_save = Arc::clone(state);
    let state_refresh = Arc::clone(state);
    let state_cancel = Arc::clone(state);
    let initial_for_cancel = initial_theme.clone();
    let initial_for_esc = initial_theme.clone();
    let filter_for_refresh = Arc::clone(&filter);
    let query_for_refresh = Arc::clone(&query);

    let dialog = Dialog::around(body)
        .title("Themes (kitten themes)")
        .button("Apply", move |s| {
            let selected = s
                .call_on_name("theme_list", |list: &mut SelectView<String>| {
                    list.selection().map(|v| (*v).clone())
                })
                .flatten();
            if let Some(name) = selected {
                let mut st = state_apply.lock().unwrap();
                st.active_theme = name.clone();
                request_preview(&st, &name, true);
            }
            s.pop_layer();
            let _ = s.focus_name("pw");
        })
        .button("Save Default", move |s| {
            let selected = s
                .call_on_name("theme_list", |list: &mut SelectView<String>| {
                    list.selection().map(|v| (*v).clone())
                })
                .flatten();
            let Some(name) = selected else {
                s.pop_layer();
                let _ = s.focus_name("pw");
                return;
            };
            let (cfg_path, target_user, notice_gen) = {
                let mut st = state_save.lock().unwrap();
                st.active_theme = name.clone();
                request_preview(&st, &name, false);
                (
                    st.config_path.clone(),
                    st.user.clone(),
                    Arc::clone(&st.theme_notice_gen),
                )
            };
            let status_msg = match cfg_path {
                Some(path) => match persist_theme(&path, &name, Some(&target_user)) {
                    Ok(()) => format!("Saved theme: {name}"),
                    Err(err) => format!("Theme applied, save failed: {err}"),
                },
                None => format!("Theme applied ({name}); no config path available"),
            };
            s.pop_layer();
            show_theme_notice(s, &notice_gen, &status_msg);
            let _ = s.focus_name("pw");
        })
        .button("Refresh", move |s| {
            let notice_gen = Arc::clone(&state_refresh.lock().unwrap().theme_notice_gen);
            let status = match refresh_kitten_cache() {
                Ok(()) => {
                    let reloaded = discover_themes();
                    let cur_filter = *filter_for_refresh.lock().unwrap();
                    let q = query_for_refresh.lock().unwrap().clone();
                    let (themes, active) = {
                        let mut st = state_refresh.lock().unwrap();
                        st.themes = reloaded;
                        (st.themes.clone(), st.active_theme.clone())
                    };
                    repopulate_picker(s, &themes, &q, cur_filter, Some(&active));
                    "Themes cache refreshed".to_string()
                }
                Err(err) => format!("Refresh failed: {err}"),
            };
            show_theme_notice(s, &notice_gen, &status);
            s.call_on_name("picker_count", |v: &mut TextView| {
                v.set_content(status);
            });
        })
        .button("Cancel", move |s| {
            {
                let st = state_cancel.lock().unwrap();
                request_preview(&st, &initial_for_cancel, false);
            }
            s.pop_layer();
            let _ = s.focus_name("pw");
        });

    let state_esc = Arc::clone(state);
    let wrapped = OnEventView::new(dialog)
        .on_event(Event::CtrlChar('f'), |s| {
            let _ = s.focus_name("picker_search");
        })
        .on_event(Event::Key(Key::Esc), move |s| {
            {
                let st = state_esc.lock().unwrap();
                request_preview(&st, &initial_for_esc, false);
            }
            s.pop_layer();
            let _ = s.focus_name("pw");
        });

    s.add_layer(wrapped);

    let themes = state.lock().unwrap().themes.clone();
    repopulate_picker(s, &themes, "", ThemeFilter::All, Some(&initial_theme));
    let _ = s.focus_name("theme_list");
}

fn to_h_align(align: TitleAlignConfig) -> HAlign {
    match align {
        TitleAlignConfig::Left => HAlign::Left,
        TitleAlignConfig::Center => HAlign::Center,
        TitleAlignConfig::Right => HAlign::Right,
    }
}

fn build_theme(cfg: &Config) -> Theme {
    let mut theme = Theme {
        shadow: false,
        borders: match cfg.ui.effective_border_style() {
            BorderStyleConfig::Simple => BorderStyle::Simple,
            BorderStyleConfig::Outset => BorderStyle::Outset,
            BorderStyleConfig::None => BorderStyle::None,
        },
        palette: Palette::terminal_default(),
    };
    // Ensure terminal-default palette inherits kitty's exact background/foreground colors.
    theme.palette[cursive::theme::PaletteColor::Background] =
        cursive::theme::Color::TerminalDefault;
    theme.palette[cursive::theme::PaletteColor::View] = cursive::theme::Color::TerminalDefault;
    theme.palette[cursive::theme::PaletteColor::Primary] = cursive::theme::Color::TerminalDefault;
    theme.palette[cursive::theme::PaletteColor::Secondary] = cursive::theme::Color::TerminalDefault;
    theme
}

fn main() -> std::io::Result<()> {
    // Ignore interactive interrupt/suspend signals so terminal keys cannot dismiss the locker.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
        libc::signal(libc::SIGTSTP, libc::SIG_IGN);
    }

    let opts = Options::parse();
    let (cfg, config_path) = load_config(opts.config.as_deref())?;

    let mut siv = cursive::crossterm();
    siv.set_theme(build_theme(&cfg));

    let themes = discover_themes();
    let active_theme = opts.theme.unwrap_or_else(|| cfg.theme.clone());
    let theme_notice_gen = Arc::new(AtomicU64::new(0));
    let preview_tx = spawn_preview_worker(siv.cb_sink().clone(), Arc::clone(&theme_notice_gen));

    let state: SharedState = Arc::new(Mutex::new(AppState {
        cfg: cfg.clone(),
        config_path,
        user: opts.user.clone(),
        themes,
        active_theme: active_theme.clone(),
        failed_attempts: 0,
        auth_in_flight: false,
        unlocked: false,
        unlock_file: opts.unlock_file,
        theme_notice_gen,
        preview_tx: preview_tx.clone(),
    }));

    siv.set_user_data(Arc::clone(&state));

    // Apply starting theme when launched standalone (or when no kitty socket pre-applied it).
    if !active_theme.eq_ignore_ascii_case(DEFAULT_THEME_NAME)
        && std::env::var("KITTY_LISTEN_ON").is_err()
    {
        let st = state.lock().unwrap();
        request_preview(&st, &active_theme, false);
    }

    let state_submit = Arc::clone(&state);
    let mut layout = LinearLayout::vertical();

    if cfg.ui.show_username {
        let user_line = if cfg.ui.username_prompt.is_empty() {
            opts.user.clone()
        } else {
            format!("{}{}", cfg.ui.username_prompt, opts.user)
        };
        layout.add_child(TextView::new(user_line));
    } else {
        layout.add_child(DummyView);
    }

    let mut pw_row = LinearLayout::horizontal();
    if !cfg.ui.prompt.is_empty() {
        pw_row.add_child(TextView::new(cfg.ui.prompt.clone()));
    }
    pw_row.add_child(
        MaskedInput::new(cfg.ui.mask_char())
            .on_submit(move |s, pw| {
                try_login(s, &state_submit, pw);
            })
            .with_name("pw")
            .fixed_width(cfg.ui.input_width),
    );
    layout.add_child(pw_row);

    let title_align = to_h_align(cfg.ui.title_align);
    let mut screen = LinearLayout::vertical();
    if cfg.ui.effective_border_style() != BorderStyleConfig::None {
        screen.add_child(
            Dialog::around(layout)
                .title(cfg.ui.title)
                .title_position(title_align),
        );
    } else {
        let mut bare = LinearLayout::vertical()
            .child(TextView::new(cfg.ui.title).h_align(title_align))
            .child(DummyView);
        bare.add_child(layout);
        screen.add_child(bare);
    }

    // Status lines appear beneath the password box: auth_status persists, theme_notice auto-clears after 3s.
    screen.add_child(
        TextView::new("")
            .h_align(HAlign::Center)
            .with_name("auth_status")
            .fixed_height(1),
    );
    screen.add_child(
        TextView::new("")
            .h_align(HAlign::Center)
            .with_name("theme_notice")
            .fixed_height(1),
    );

    if cfg.ui.show_theme_hint {
        screen.add_child(
            TextView::new("Ctrl+T: next theme  Ctrl+P: theme picker")
                .h_align(HAlign::Center),
        );
    }

    siv.add_layer(screen);

    let state_cycle = Arc::clone(&state);
    siv.add_global_callback(Event::CtrlChar('t'), move |s| {
        if s.find_name::<SelectView<String>>("theme_list").is_none() {
            cycle_theme(&state_cycle);
        }
    });

    let state_picker = Arc::clone(&state);
    siv.add_global_callback(Event::CtrlChar('p'), move |s| {
        open_theme_picker(s, &state_picker);
    });

    // Clear cursive's default Ctrl+C quit handler and swallow Exit/Ctrl+C/Ctrl+Z/Ctrl+\.
    siv.clear_global_callbacks(Event::CtrlChar('c'));
    siv.clear_global_callbacks(Event::Exit);
    siv.add_global_callback(Event::CtrlChar('c'), |_s| {});
    siv.add_global_callback(Event::CtrlChar('z'), |_s| {});
    siv.add_global_callback(Event::Exit, |_s| {});

    siv.run();

    let _ = preview_tx.send(PreviewRequest::Shutdown);

    let unlocked = state.lock().unwrap().unlocked;
    if !unlocked {
        std::process::exit(1);
    }
    Ok(())
}
