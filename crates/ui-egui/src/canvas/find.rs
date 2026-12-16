// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
// PLAN: the `lantern` dependency in crates/ui-egui/Cargo.toml needs the `text` feature for `lantern::text` (owner: pdf-hub-w1).
use std::collections::BTreeSet;

use lantern::behavior::kurbo::Point;
use lantern::behavior::overlay::Align;
use lantern::pages::ui::TextMark;
use lantern::text::find::{FindMatches, FindOptions};
use lantern::text::ui::find::{FindBar, FindBarState, FindRequest};
use lantern::ui::canvas_controls::TaskBar;
use lantern::ui::choice::Checkbox;
use lantern::ui::contract::{Bind, Props as _, Show as _};
use lantern_pdf_engine::{RedactRegex, RegexError};

use super::{DocView, Rect, ViewAction};

/// The find bar (⌘F): query, matches across the document, current match.
#[derive(Default)]
pub struct Find {
    pub query: String,
    /// Find options shared by the bar and the Search panel.
    pub options: FindOptions,
    /// The matches in document order and the current one; it owns following the search's start page.
    pub matches: FindMatches,
    /// Whether the bar was just asked for (⌘F, Advanced Search), so its field takes the keyboard.
    pub bar: FindBarState,
    /// The query the matches belong to.
    pub case_query: String,
    /// Shown in the Search panel (Advanced Search) instead of the find bar.
    pub in_panel: bool,
    /// Find and replace (in Edit text mode): the Replace row shows, with what replaces a match.
    pub replacing: bool,
    pub replacement: String,
    pub(super) pages: SearchPages,
    regex: Option<RedactRegex>,
    regex_error: Option<RegexError>,
    pub(super) regex_pages: BTreeSet<usize>,
}

/// A single walk around the document, with separately invalidated pages to revisit.
#[derive(Default)]
pub(super) struct SearchPages {
    start: Option<usize>,
    visited: usize,
    invalid: BTreeSet<usize>,
}

impl SearchPages {
    pub(super) fn next(&mut self, current: usize, count: usize) -> Option<usize> {
        while let Some(page) = self.invalid.pop_first() {
            if page < count {
                return Some(page);
            }
        }
        if self.visited >= count {
            return None;
        }
        let start = *self.start.get_or_insert(current.min(count - 1));
        let page = (start + self.visited) % count;
        self.visited += 1;
        Some(page)
    }

    pub(super) fn invalidate(&mut self, page: usize) {
        self.invalid.insert(page);
    }

    pub(super) fn pending(&self, count: usize) -> bool {
        self.visited < count || !self.invalid.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_walk_wraps_once_and_only_revisits_invalidated_pages() {
        let mut search = SearchPages::default();
        assert_eq!(search.next(3, 0), None);
        assert_eq!(search.next(3, 5), Some(3));
        let rest: Vec<_> = std::iter::from_fn(|| search.next(0, 5)).collect();
        assert_eq!(rest, vec![4, 0, 1, 2]);
        assert!(!search.pending(5));

        search.invalidate(1);
        search.invalidate(1);
        assert!(search.pending(5));
        assert_eq!(search.next(2, 5), Some(1));
        assert_eq!(search.next(2, 5), None);

        search = SearchPages::default();
        assert_eq!(search.next(2, 3), Some(2), "a new document or query starts a fresh walk");
    }

    #[test]
    fn visible_marks_refresh_for_page_range_and_current_match_changes() {
        let mut find = Find::default();
        find.matches.set_page(0, vec![1..2]);
        find.matches.set_page(1, vec![4..6]);
        let page = |index| super::super::PlacedPage::new(index, Rect::NOTHING, 1.0, (0.0, 0.0));
        let mut cache = VisibleMarks::default();
        let marks = cache.get(Some(&find), &[page(1)]);
        assert_eq!(marks.len(), 1);
        assert_eq!((marks[0].page, marks[0].glyphs.clone(), marks[0].current), (1, 4..6, false));

        find.matches.pick(1);
        assert!(cache.get(Some(&find), &[page(1)])[0].current);
        find.matches.set_page(1, vec![6..7]);
        assert_eq!(cache.get(Some(&find), &[page(1)])[0].glyphs, 6..7);
        assert_eq!(cache.get(Some(&find), &[page(0)])[0].page, 0);
        assert!(cache.get(None, &[page(0)]).is_empty());
    }
}

/// The last visible set of marks. FindMatches keeps the index in page order, so drawing does
/// two binary searches per visible page and reuses the markers until one of their inputs changes.
#[derive(Default)]
pub(super) struct VisibleMarks(Vec<TextMark>);

impl VisibleMarks {
    pub(super) fn get(&mut self, find: Option<&Find>, pages: &[super::PlacedPage]) -> &[TextMark] {
        let Some(find) = find else {
            self.0.clear();
            return &self.0;
        };
        let matches = find.matches.matches();
        let current = find.matches.current();
        let visible = move || {
            pages.iter().flat_map(move |placed| {
                let start = matches.partition_point(|m| m.page < placed.page);
                let end = matches.partition_point(|m| m.page <= placed.page);
                (start..end).map(move |i| (&matches[i], current == Some(i)))
            })
        };
        if !self.0.iter().map(|m| (m.page, &m.glyphs, m.current)).eq(visible().map(|(m, current)| (m.page, &m.range, current))) {
            self.0.clear();
            self.0.extend(visible().map(|(m, current)| TextMark::new(m.page, m.range.clone(), current)));
        }
        &self.0
    }
}

impl Find {
    pub(crate) fn active(&self) -> bool {
        !self.case_query.trim().is_empty() && self.regex_error.is_none()
    }

    pub(crate) fn searched(&self, extracted: usize, failed: usize) -> usize {
        (if self.options.regex { self.regex_pages.len() } else { extracted }) + failed
    }

    pub(crate) fn regex_error(&self) -> Option<&'static str> {
        match self.regex_error.as_ref()? {
            RegexError::Empty | RegexError::Invalid(_) => Some(tl!("Invalid or too complex regular expression.")),
            RegexError::TooLong(_) => Some(tl!("The regular expression is too long.")),
            RegexError::MatchesEmpty => Some(tl!("The regular expression must match at least one character.")),
            RegexError::TooManyMatches => Some(tl!("Too many matches on one page. Narrow the regular expression.")),
        }
    }

    pub(super) fn regex_match_limit_reached(&self) -> bool {
        matches!(self.regex_error, Some(RegexError::TooManyMatches))
    }

    /// The matches as highlights for the page view's text marks, the current one stronger.
    pub fn marks(&self) -> Vec<TextMark> {
        let current = self.matches.current();
        self.matches.matches().iter().enumerate().map(|(i, m)| TextMark::new(m.page, m.range.clone(), current == Some(i))).collect()
    }
}

impl DocView {
    /// Open the find bar (or focus it if already open).
    pub fn open_find(&mut self) {
        let f = self.find.get_or_insert_with(Find::default);
        f.bar.open();
    }

    /// Open the find bar with its Replace row (Edit text mode shows it): the Find field takes the
    /// keyboard while it is empty, else the Replace field.
    pub fn open_replace(&mut self) {
        let f = self.find.get_or_insert_with(Find::default);
        f.in_panel = false;
        f.replacing = true;
        f.bar.open_replace();
        if std::mem::take(&mut f.options.regex) {
            self.rerun_find();
        }
    }

    /// Restart the search. Regex pages are matched in bounded batches by the text cache.
    pub fn rerun_find(&mut self) {
        let current = self.view.current;
        let Some(f) = self.find.as_mut() else { return };
        f.case_query = f.query.clone();
        f.pages = SearchPages::default();
        f.regex = None;
        f.regex_error = None;
        f.regex_pages.clear();
        // Refining the query keeps the page the reader started searching from, even when an
        // automatic choice has already scrolled them to a match.
        let from = f.matches.from().unwrap_or(current);
        f.matches = FindMatches::new(from);
        if f.case_query.trim().is_empty() {
            return;
        }
        if f.options.regex {
            match RedactRegex::compile(&f.case_query, None, f.options.match_case) {
                Ok(regex) => f.regex = Some(regex),
                Err(error) => f.regex_error = Some(error),
            }
            return;
        }
        let mut pages: Vec<usize> = self.session.texts.keys().copied().collect();
        pages.sort();
        let mut reveal = false;
        for &p in &pages {
            if let Some(text) = self.session.texts.get(&p) {
                reveal |= f.matches.set_page(p, text.find_opts(&f.case_query, f.options.match_case, f.options.whole_word));
            }
        }
        let target = f.matches.current_match().map(|m| m.page).filter(|_| reveal);
        if let Some(p) = target {
            self.flash_match(p);
        }
    }

    pub(super) fn refresh_find_page(&mut self, page: usize) {
        let (Some(f), Some(text)) = (self.find.as_mut(), self.session.texts.get(&page)) else { return };
        if !f.active() {
            return;
        }
        let hits = if let Some(regex) = &f.regex {
            if !f.regex_pages.insert(page) {
                return;
            }
            let mut error = None;
            let hits = text.find_with(|chars| match regex.find_opts(chars, f.options.whole_word) {
                Ok(hits) => hits,
                Err(problem) => {
                    error = Some(problem);
                    Vec::new()
                }
            });
            if let Some(error) = error {
                f.regex_error = Some(error);
                f.matches = FindMatches::new(f.matches.from().unwrap_or(self.view.current));
                return;
            }
            hits
        } else {
            text.find_opts(&f.case_query, f.options.match_case, f.options.whole_word)
        };
        let reveal = f.matches.set_page(page, hits);
        let target = f.matches.current_match().map(|m| m.page).filter(|_| reveal);
        if let Some(p) = target {
            self.flash_match(p);
        }
    }

    /// Go to match `i` (the Search panel's results).
    pub fn go_to_match(&mut self, i: usize) {
        let Some(f) = self.find.as_mut() else { return };
        if i >= f.matches.len() {
            return;
        }
        f.matches.pick(i);
        self.show_current_match();
    }

    /// Move to the next/previous match.
    pub fn find_step(&mut self, forward: bool) {
        let Some(f) = self.find.as_mut() else { return };
        if f.matches.step(!forward).is_none() {
            return;
        }
        self.show_current_match();
    }

    /// Show the current match, which the matches already chose (the find bar and the Search panel
    /// step or pick it). Only explicit search navigation joins history; background refresh uses
    /// `flash_match` alone.
    pub(super) fn show_current_match(&mut self) {
        let Some(p) = self.find.as_ref().and_then(|f| f.matches.current_match()).map(|m| m.page) else { return };
        self.go_to_page(p);
        self.flash_match(p);
    }

    /// The centre of the current match in page points on its displayed page (from the top-left
    /// corner, after the view rotation), where the page view's go-to point takes it.
    fn match_centre(&self) -> Option<Point> {
        let m = self.find.as_ref()?.matches.current_match()?;
        let glyphs = self.session.texts.get(&m.page)?.glyphs.get(m.range.clone())?;
        let [x0, y0, x1, y1] = glyphs.iter().map(|g| g.rect).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
        let &(w, h) = self.page_sizes.get(m.page).filter(|(w, h)| *w > 0.0 && *h > 0.0)?;
        let (w, h) = (f64::from(w), f64::from(h));
        let cx = (f64::from(x0 + x1) / 2.0).clamp(0.0, w);
        let cy = (f64::from(y0 + y1) / 2.0).clamp(0.0, h);
        // Turned clockwise by the view rotation.
        Some(match self.view.rotation % 360 {
            90 => Point::new(h - cy, cx),
            180 => Point::new(w - cx, h - cy),
            270 => Point::new(cy, w - cx),
            _ => Point::new(cx, cy),
        })
    }

    fn flash_match(&mut self, page: usize) {
        // Put the match's centre at the window's centre, as Acrobat does (#3530) and as a /FitR
        // destination's rectangle is: a page wider or taller than the window no longer leaves it
        // off to one side or near an edge.
        // Finite only: a hostile page's glyphs can span -inf..inf, and NaN survives `clamp`.
        if let Some(centre) = self.match_centre().filter(|c| c.x.is_finite() && c.y.is_finite()) {
            self.view.go_to_point(page, centre, (0.5, 0.5));
        } else {
            // The match line's top, centred on that axis alone (a NaN axis keeps its offset).
            let top = self
                .find
                .as_ref()
                .and_then(|f| f.matches.current_match())
                .and_then(|m| self.session.texts.get(&m.page).and_then(|t| t.glyphs.get(m.range.start)))
                .map(|g| f64::from(g.rect[1]))
                .zip(self.page_sizes.get(page).map(|&(_, h)| f64::from(h)))
                .filter(|(y, h)| y.is_finite() && h.is_finite() && *h > 0.0);
            match top {
                Some((y, h)) => self.view.go_to_point(page, Point::new(f64::NAN, y.clamp(0.0, h)), (0.5, 0.5)),
                None => self.view.go_to(page),
            }
        }
    }

    /// Ends automatic search following after the reader navigated or scrolled the view. A
    /// programmatic search flash never comes through here, so that its own scroll cannot be
    /// mistaken for the reader's.
    pub(super) fn end_find_following(&mut self) {
        if let Some(f) = self.find.as_mut() {
            f.matches.stop_following();
        }
    }
}

/// The find bar at the page view's top edge, end-aligned. In Edit text mode (`editing`) it offers a
/// Replace row: Replace changes the highlighted match, Replace all every match, each inside its own
/// paragraph.
pub(super) fn find_bar(view: &mut DocView, pages: usize, area: Rect, editing: bool, ui: &mut egui::Ui) {
    let key = view.pane.key;
    let Some(find) = view.find.as_mut() else { return };
    // The Search panel shows this search.
    if find.in_panel {
        return;
    }
    let searched = find.searched(view.session.texts.len(), view.session.text_failed.len());
    let before = find.options.regex;
    // One id per pane, so two panes' bars do not share a field id (and so the focus).
    let shown = ui
        .push_id(("find-bar", key), |ui| {
            TaskBar::at_edge(tl!("Find"), Align::End).show(ui, area.shrink2(egui::vec2(6.0, 12.0)), |ui, _cx| {
                let error = find.regex_error();
                let Find { query, options, matches, bar, replacement, replacing, .. } = &mut *find;
                if editing {
                    options.regex = false;
                }
                let mut find_bar = FindBar::new(query, options, matches).state(bar);
                if error.is_none() {
                    find_bar = find_bar.progress(searched, pages);
                }
                if editing {
                    find_bar = find_bar.replace(replacement, replacing);
                }
                let out = find_bar.show(ui);
                if !editing {
                    Checkbox::new(Bind::bound(&mut options.regex)).label(tl!("Use regular expressions").to_string()).show(ui);
                    if let Some(error) = error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                }
                out
            })
        })
        .inner;
    let Some(out) = shown.inner else { return };
    if out.closed {
        view.find = None;
        return;
    }
    let mode_changed = before != find.options.regex;
    if out.search || mode_changed {
        view.rerun_find();
        ui.ctx().request_repaint();
    }
    if !mode_changed {
        match out.request {
            Some(FindRequest::Replace { .. }) => view.pending_action = Some(ViewAction::Replace { all: false }),
            Some(FindRequest::ReplaceAll { .. }) => view.pending_action = Some(ViewAction::Replace { all: true }),
            _ => {}
        }
    }
    if out.stepped {
        // The bar already stepped the matches.
        view.show_current_match();
    }
}
