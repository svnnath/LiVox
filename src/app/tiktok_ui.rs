//! The TikTok LIVE topic (category) and game rows of Settings › Stream, and reading TikTok's
//! lists of them (`tiktok::CatalogJob`) in the signed-in browser profile. The lists are TikTok's
//! own, cached in `tiktok-categories.json`; an id can also be typed in by hand.

use super::*;
use crate::tiktok::{CatalogEvent, CatalogJob, LoginBrowser, TikTokCatalog};

/// The lists, the refresh in progress and what it came to, and the game search.
#[derive(Default)]
pub(super) struct TikTokUi {
    /// Read from the cache the first time the rows are shown.
    catalog: Option<TikTokCatalog>,
    job: Option<CatalogJob>,
    /// The last refresh's outcome, and whether it failed.
    status: Option<(String, bool)>,
    game_filter: String,
    manual_open: bool,
}

impl TikTokUi {
    fn catalog(&mut self) -> &TikTokCatalog {
        self.catalog.get_or_insert_with(TikTokCatalog::load)
    }

    /// Starts reading TikTok's lists in `browser`'s profile (one refresh at a time).
    pub fn refresh(&mut self, browser: LoginBrowser, ctx: &egui::Context) {
        if self.job.is_none() {
            self.status = None;
            self.job = Some(CatalogJob::start(browser, ctx.clone()));
        }
    }

    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    /// Takes the refresh's outcome when it comes: the lists are kept and cached.
    pub fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        let event = match job.rx.try_recv() {
            Ok(event) => event,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => CatalogEvent::Failed(tr!("La ventana de TikTok se cerró.", "The TikTok window was closed.").to_owned()),
        };
        self.job = None;
        self.status = Some(match event {
            CatalogEvent::Loaded(catalog) => {
                let text = tr!("{} categorías y {} juegos cargados.", "{} categories and {} games loaded.", catalog.topics.len(), catalog.games.len());
                let saved = catalog.save();
                self.catalog = Some(catalog);
                match saved {
                    Ok(()) => (text, false),
                    Err(e) => (format!("{text} {}", tr!("No se pudieron guardar: {}", "They could not be saved: {}", e)), true),
                }
            }
            CatalogEvent::NotSignedIn => {
                (tr!("Inicia sesión en TikTok para cargar las categorías.", "Sign in to TikTok first to load categories.").to_owned(), true)
            }
            CatalogEvent::Failed(e) => (tr!("No se pudieron cargar las categorías: {}", "Could not load the categories: {}", e), true),
        });
    }
}

/// The name of the Game Tag row's search drop-down (`search_combo::SearchIds`).
const GAME_COMBO: &str = "tiktok_game";

/// The browser the TikTok login opens (in the Stream page's grid): Automatic, or one of the
/// Chromium browsers. Those not installed are shown but cannot be picked.
pub(super) fn browser_row(ui: &mut egui::Ui, stream: &mut StreamConfig) {
    ui.label(tr!("Navegador", "Browser"));
    let automatic = tr!("Automático", "Automatic");
    let auto_text = match LoginBrowser::Auto.resolve_cached() {
        Some(found) => format!("{automatic} ({})", found.name()),
        None => automatic.to_owned(),
    };
    let shown = if stream.tiktok_browser == LoginBrowser::Auto { auto_text.clone() } else { stream.tiktok_browser.name().to_owned() };
    ComboBox::from_id_salt("tiktok_browser").width(220.0).selected_text(shown).show_ui(ui, |ui| {
        if ui.selectable_label(stream.tiktok_browser == LoginBrowser::Auto, auto_text).clicked() {
            stream.tiktok_browser = LoginBrowser::Auto;
        }
        for browser in LoginBrowser::INSTALLABLE {
            let installed = browser.is_installed();
            let picked = ui.add_enabled_ui(installed, |ui| ui.selectable_label(stream.tiktok_browser == browser, browser.name())).inner.clicked();
            if picked {
                stream.tiktok_browser = browser;
            }
        }
    });
    ui.end_row();
}

/// The topic, game and manual id rows (in the Stream page's grid), under Live Title.
pub(super) fn topic_rows(ui: &mut egui::Ui, stream: &mut StreamConfig, state: &mut TikTokUi, refresh: &mut bool) {
    let busy = state.busy();
    let status = state.status.clone();
    let catalog = state.catalog().clone();
    // The browser whose signed-in profile Refresh reads from.
    let browser = stream.tiktok_browser.shown_name();

    ui.label(tr!("Categoría", "Category"));
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            let button = tr!("Actualizar", "Refresh");
            let none = tr!("Ninguna", "None");
            let shown = match stream.tiktok_hashtag_id {
                None => none.to_owned(),
                Some(_) if !stream.tiktok_hashtag_name.is_empty() => stream.tiktok_hashtag_name.clone(),
                Some(id) => format!("#{id}"),
            };
            ComboBox::from_id_salt("tiktok_topic").width(fit(ui, 220.0, button_width(ui, button) + 24.0)).selected_text(shown).show_ui(ui, |ui| {
                if ui.selectable_label(stream.tiktok_hashtag_id.is_none(), none).clicked() {
                    (stream.tiktok_hashtag_id, stream.tiktok_hashtag_name) = (None, String::new());
                }
                for topic in &catalog.topics {
                    if ui.selectable_label(stream.tiktok_hashtag_id == Some(topic.id), &topic.title).clicked() {
                        (stream.tiktok_hashtag_id, stream.tiktok_hashtag_name) = (Some(topic.id), topic.title.clone());
                    }
                }
            });
            if busy {
                ui.spinner();
            } else if ui
                .button(button)
                .on_hover_text(tr!(
                    "Lee de TikTok las categorías y los juegos de LIVE, con la cuenta conectada en {}.",
                    "Reads TikTok's LIVE categories and games, with the account signed in to {}.",
                    browser
                ))
                .clicked()
            {
                *refresh = true;
            }
        });
        let (text, color) = match &status {
            Some((text, failed)) => (text.clone(), if *failed { pal().red } else { pal().green }),
            None if busy => (tr!("Cargando categorías de TikTok…", "Loading TikTok categories…").to_owned(), pal().text_secondary),
            None if catalog.is_empty() => (tr!("Pulsa Actualizar para cargar las categorías de TikTok.", "Press Refresh to load TikTok's categories.").to_owned(), pal().text_secondary),
            None => (tr!("{} categorías, {} juegos", "{} categories, {} games", catalog.topics.len(), catalog.games.len()), pal().text_secondary),
        };
        ui.add(egui::Label::new(RichText::new(text).small().color(color)).wrap());
    });
    ui.end_row();

    ui.label(tr!("Juego", "Game Tag"));
    ui.horizontal(|ui| {
        let none = tr!("Ninguno", "None");
        let shown = match stream.tiktok_game_tag_id {
            None => none.to_owned(),
            Some(_) if !stream.tiktok_game_tag_name.is_empty() => stream.tiktok_game_tag_name.clone(),
            Some(id) => format!("#{id}"),
        };
        let clear = "×";
        let width = fit(ui, 220.0, button_width(ui, clear));
        super::search_combo::search_combo(ui, GAME_COMBO, width, &shown, super::search_combo::SearchBox { filter: &mut state.game_filter, hint: tr!("Buscar juego…", "Search game…") }, 300.0, |ui, filter| {
            let mut picked = false;
            if super::search_combo::search_row(ui, stream.tiktok_game_tag_id.is_none(), none).clicked() {
                (stream.tiktok_game_tag_id, stream.tiktok_game_tag_name) = (None, String::new());
                picked = true;
            }
            // A few hundred rows at most: enough to scroll, not so many the menu is slow.
            for game in catalog.games_matching(filter).take(300) {
                if super::search_combo::search_row(ui, stream.tiktok_game_tag_id == Some(game.id), &game.name).clicked() {
                    (stream.tiktok_game_tag_id, stream.tiktok_game_tag_name) = (Some(game.id), game.name.clone());
                    picked = true;
                }
            }
            picked
        });
        if ui.add_enabled(stream.tiktok_game_tag_id.is_some(), Button::new(clear)).on_hover_text(tr!("Quitar el juego", "Clear the game")).clicked() {
            (stream.tiktok_game_tag_id, stream.tiktok_game_tag_name) = (None, String::new());
        }
    });
    ui.end_row();

    ui.label("");
    ui.vertical(|ui| {
        let header = egui::CollapsingHeader::new(tr!("IDs manuales", "Manual IDs")).id_salt("tiktok_manual").open(Some(state.manual_open)).show(ui, |ui| {
            egui::Grid::new("tiktok_manual_grid").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                id_field(ui, tr!("ID de categoría", "Category ID"), &mut stream.tiktok_hashtag_id, &mut stream.tiktok_hashtag_name);
                id_field(ui, tr!("ID de juego", "Game Tag ID"), &mut stream.tiktok_game_tag_id, &mut stream.tiktok_game_tag_name);
            });
            ui.add(
                egui::Label::new(
                    RichText::new(tr!("Solo si la lista no tiene la que buscas: usa los IDs de TikTok.", "Only if the list lacks the one you want: use TikTok's own IDs."))
                        .small()
                        .color(pal().text_secondary),
                )
                .wrap(),
            );
        });
        if header.header_response.clicked() {
            state.manual_open = !state.manual_open;
        }
    });
    ui.end_row();
}

/// A typed id: digits only, empty for none. A typed id forgets the name the list gave.
fn id_field(ui: &mut egui::Ui, label: &str, id: &mut Option<u64>, name: &mut String) {
    ui.label(label);
    let mut text = id.map(|i| i.to_string()).unwrap_or_default();
    if ui.add(egui::TextEdit::singleline(&mut text).desired_width(160.0).char_limit(20)).changed() {
        let digits: String = text.chars().filter(char::is_ascii_digit).collect();
        let typed = digits.parse::<u64>().ok().filter(|v| *v > 0);
        if typed != *id {
            (*id, *name) = (typed, String::new());
        }
    }
    ui.end_row();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiktok::{TikTokCategory, TikTokGameTag};

    /// The Game Tag row as Settings › Stream shows it: in a modal, a scroll area and the grid.
    #[test]
    fn the_game_search_keeps_its_list_open_until_a_game_is_picked() {
        use super::super::search_combo::{SearchIds, testing::Driver};
        let _language = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Language::English);
        let mut games: Vec<TikTokGameTag> = ["Minecraft", "Mobile Legends", "Valorant", "Free Fire"]
            .iter()
            .enumerate()
            .map(|(i, name)| TikTokGameTag { id: 100 + i as u64, name: (*name).into() })
            .collect();
        games.extend((0..80).map(|i| TikTokGameTag { id: 1000 + i, name: format!("Test Game {i:02}") }));
        let catalog = TikTokCatalog { topics: vec![TikTokCategory { id: 7, title: "Gaming".into() }], games, fetched_at_unix: 1 };
        let state = std::cell::RefCell::new(TikTokUi { catalog: Some(catalog), ..TikTokUi::default() });
        let stream = std::cell::RefCell::new(StreamConfig::default());
        let modal_closed = std::cell::Cell::new(false);
        let mut d = Driver::new(|ctx: &egui::Context| {
            let response = egui::Modal::new(egui::Id::unique("test settings")).show(ctx, |ui| {
                ui.set_width(520.0);
                ui.heading("Settings");
                egui::ScrollArea::vertical().id_salt("settings page").max_height(452.0).show(ui, |ui| {
                    egui::Grid::new("stream").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                        let mut refresh = false;
                        topic_rows(ui, &mut stream.borrow_mut(), &mut state.borrow_mut(), &mut refresh);
                    });
                });
            });
            // What Settings does with it: Escape or a click on the backdrop would cancel it.
            if response.should_close() {
                modal_closed.set(true);
            }
        });
        let ids = SearchIds::new(GAME_COMBO);
        let none = d.drawn.iter().filter(|(t, _)| t == "None").map(|(_, r)| *r).max_by(|a, b| a.top().total_cmp(&b.top())).expect("the Game Tag row shows None");
        let button = none.center();
        let label = d.text_at("Game Tag").expect("the Game Tag label").center();

        d.search_box_keeps_the_list_open(ids, button, "Minecraft", "mob", "Mobile Legends", "Valorant");
        let mobile = d.text_at("Mobile Legends").unwrap().center();
        d.click(mobile);
        assert_eq!((stream.borrow().tiktok_game_tag_id, stream.borrow().tiktok_game_tag_name.as_str()), (Some(101), "Mobile Legends"));
        assert!(!d.open(ids), "picking a game closes the list");
        assert_eq!(state.borrow().game_filter, "", "the search is cleared after a pick");
        let button = d.text_at("Mobile Legends").expect("the button shows the game picked").center();
        d.list_closes_cleanly(ids, button, label);
        assert!(!modal_closed.get(), "closing the list (Escape included) leaves Settings open");
        assert_eq!(stream.borrow().tiktok_game_tag_id, Some(101), "closing without a pick changes nothing");

        // "None" in the list takes the game away.
        d.click(button);
        let rows: Vec<Rect> = d.drawn.iter().filter(|(t, _)| t == "None").map(|(_, r)| *r).collect();
        let popup = d.rect_of(ids.popup);
        let none_row = rows.into_iter().find(|r| popup.contains(r.center())).expect("None is listed");
        d.click(none_row.center());
        assert_eq!(stream.borrow().tiktok_game_tag_id, None);
        assert!(!d.open(ids));
        crate::i18n::set(crate::i18n::Language::Spanish);
    }
}

