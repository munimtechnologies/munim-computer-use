//! Which children of a scrolled list are on screen, without reading the rows
//! above them one at a time. Everything here is pure: `linux.rs` supplies the
//! reads, and falls back to its row-by-row scan when a search finds nothing.

use super::outline::Bounds;

/// An AT-SPI rectangle: x, y, width, height.
pub type Rect = (i32, i32, i32, i32);

/// Where a hidden child lies relative to the visible part of its list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Above,
    Below,
    /// Level with the view, but left or right of it. Counts as hidden like
    /// any other: a sheet's row goes on for 16,384 cells.
    Beside,
    /// Inside the view by its rectangle, yet reported hidden (clipped by
    /// something else).
    Within,
    /// The toolkit gives no rectangle (GTK3 rows scrolled away, most errors).
    Unknown,
}

/// What a quick look at one child found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Visible,
    Hidden(Place),
    /// A row or column header: goes with the cells after it. Qt reports every
    /// row header as showing, at a place that ignores scrolling.
    Header,
}

/// The visible part of a list, in window and in screen coordinates.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub window: Option<Bounds>,
    pub screen: Option<Bounds>,
    /// For a container taller than its view, how far down it the view starts
    /// and how much of it shows, as shares of its height. More than one start
    /// when its position has wrapped around.
    pub share: Option<(Vec<f64>, f64)>,
}

/// Usable as a rectangle: GTK3 answers i32::MIN for what it does not show.
pub fn bounds(rect: Option<Rect>) -> Option<Bounds> {
    rect.filter(|(x, y, _, _)| *x != i32::MIN && *y != i32::MIN)
        .map(|(x, y, width, height)| Bounds::new(f64::from(x), f64::from(y), f64::from(width), f64::from(height)))
        .filter(Bounds::has_area)
}

/// X11 positions are 16-bit, so inside a GTK3 viewport scrolled past 32,767
/// pixels everything reads as a multiple of 65,536 off.
const TURN: i32 = 1 << 16;

/// A position in such a viewport put back near the window.
pub fn unwrap((x, y, width, height): Rect) -> Rect {
    let near = |at: i32| if at == i32::MIN { at } else { (i64::from(at) + i64::from(TURN / 2)).rem_euclid(i64::from(TURN)) as i32 - TURN / 2 };
    (near(x), near(y), width, height)
}

/// Taller than positions reach, so its own does not say whether it shows.
pub fn is_too_tall(rect: Rect) -> bool {
    rect.3 >= TURN / 2
}

/// Whether window coordinates can be trusted: Qt 5 shifts the size along with
/// the origin, and GTK4 has only window coordinates.
fn window_is_sound(window: Option<Rect>, screen: Option<Rect>) -> bool {
    matches!((window, screen), (Some(window), Some(screen)) if (window.2, window.3) == (screen.2, screen.3))
}

impl View {
    /// The view of a container, given the clip around it. `wraps` inside a
    /// viewport whose positions wrap around (see `unwrap`).
    pub fn of(window: Option<Rect>, screen: Option<Rect>, clip: Option<Bounds>, wraps: bool) -> Self {
        if wraps && let (Some(own), Some(clip)) = (window, clip) && is_too_tall(own) {
            let (y, height) = (f64::from(own.1), f64::from(own.3));
            let starts = (0..).map(|turn| (clip.y - y + f64::from(turn) * f64::from(TURN)) / height).take_while(|start| *start < 1.0);
            return Self { window: Some(clip), screen: None, share: Some((starts.filter(|start| *start >= 0.0).collect(), clip.height / height)) };
        }
        let sound = window_is_sound(window, screen);
        let (own, on_screen) = (bounds(window).filter(|_| sound), bounds(screen));
        let within = |own: Bounds, clip: Option<Bounds>| clip.map_or(own, |clip| own.intersect(&clip));
        // The clip is in window coordinates; the container's two rectangles
        // say how far those are from the screen's.
        let shifted = own.zip(on_screen).zip(clip).map(|((own, on_screen), clip)| {
            Bounds::new(clip.x + on_screen.x - own.x, clip.y + on_screen.y - own.y, clip.width, clip.height)
        });
        let window = own.map(|own| within(own, clip)).filter(Bounds::has_area);
        Self {
            window,
            screen: on_screen.map(|own| within(own, shifted)).filter(Bounds::has_area),
            share: own
                .zip(window)
                .filter(|(own, view)| own.height > view.height)
                .map(|(own, view)| (vec![(view.y - own.y) / own.height], view.height / own.height)),
        }
    }

    pub fn place(&self, window: Option<Rect>, screen: Option<Rect>) -> Place {
        let (rect, view) = if window_is_sound(window, screen) { (window, self.window) } else { (screen, self.screen) };
        let (Some(rect), Some(view)) = (bounds(rect), view) else { return Place::Unknown };
        if rect.y + rect.height <= view.y {
            Place::Above
        } else if rect.y >= view.y + view.height {
            Place::Below
        } else if rect.overlaps(&view) {
            Place::Within
        } else {
            Place::Beside
        }
    }

    /// Screen points likely to land on a row, for the app's own hit test. The
    /// first ones avoid row headers and short rows, unless the `top` row is
    /// wanted.
    pub fn points(&self, top: bool) -> Vec<(i32, i32)> {
        let Some(view) = self.screen else { return Vec::new() };
        let first = (20.0, (10.0 / view.height).min(0.5));
        [(20.0, 0.5), (80.0, 0.5), (view.width / 2.0, 0.5), (20.0, 0.25), (20.0, 0.75)]
            .iter()
            .rev()
            .chain(top.then_some(&first))
            .rev()
            .map(|(dx, share)| ((view.x + f64::min(*dx, view.width / 2.0)) as i32, (view.y + view.height * share) as i32))
            .collect()
    }
}

/// Looks at several children in one go, and how many more looks are allowed.
pub struct Looker<'a, F> {
    pub look: F,
    pub left: &'a mut usize,
}

impl<F: FnMut(&[usize]) -> Vec<Look>> Looker<'_, F> {
    fn at(&mut self, indexes: &[usize]) -> Option<Vec<Look>> {
        *self.left = self.left.checked_sub(indexes.len())?;
        Some((self.look)(indexes)).filter(|looks| looks.len() == indexes.len())
    }
}

/// How many children to look at in one batch, at first and at most.
const BATCH: usize = 16;
const BATCH_MAX: usize = 64;

/// The visible children (and headers met) going one way from `from`, within
/// `low..high`. Stops past the edge of the view, or after `gap` hidden
/// children in a row that say neither. `None` when out of looks.
fn reach<F: FnMut(&[usize]) -> Vec<Look>>(
    looker: &mut Looker<'_, F>, from: usize, low: usize, high: usize, back: bool, gap: usize, found: &mut Vec<(usize, bool)>,
) -> Option<()> {
    let (mut run, mut batch) = (0, BATCH);
    let mut next = from;
    loop {
        let indexes: Vec<usize> = if back {
            (low..next).rev().take(batch).collect()
        } else {
            (next..high).take(batch).collect()
        };
        let Some(&last) = indexes.last() else { return Some(()) };
        for (index, look) in indexes.iter().zip(looker.at(&indexes)?) {
            match look {
                Look::Visible => {
                    found.push((*index, false));
                    run = 0;
                }
                Look::Header => found.push((*index, true)),
                Look::Hidden(Place::Above) if back => return Some(()),
                Look::Hidden(Place::Below) if !back => return Some(()),
                // The hit was a header that sticks to the top while its rows
                // scroll (or a footer): the view is still to come.
                Look::Hidden(Place::Above | Place::Below) => {}
                Look::Hidden(_) => {
                    run += 1;
                    if run >= gap {
                        return Some(());
                    }
                }
            }
        }
        next = if back { last } else { last + 1 };
        batch = (batch * 2).min(BATCH_MAX);
    }
}

/// In outline order, with only the headers whose own row has something visible.
fn settle(mut found: Vec<(usize, bool)>) -> Vec<usize> {
    found.sort_unstable();
    let kept = |at: usize| !found[at].1 || found.get(at + 1).is_some_and(|next| !next.1);
    (0..found.len()).filter(|at| kept(*at)).map(|at| found[at].0).collect()
}

/// The visible children around `hit`, which is one of them, in `low..total`.
pub fn around<F: FnMut(&[usize]) -> Vec<Look>>(looker: &mut Looker<'_, F>, hit: usize, low: usize, total: usize, gap: usize) -> Option<Vec<usize>> {
    // A gap of hidden rows (filtered out, collapsed) can sit inside the view.
    let gap = gap.max(BATCH);
    let mut found = vec![(hit, false)];
    reach(looker, hit, low, total, true, gap, &mut found)?;
    reach(looker, hit + 1, low, total, false, gap, &mut found)?;
    Some(settle(found))
}

/// The visible children from `from` on, in a table wider than its view.
pub fn onward<F: FnMut(&[usize]) -> Vec<Look>>(looker: &mut Looker<'_, F>, from: usize, total: usize, gap: usize) -> Option<Vec<usize>> {
    let mut found = Vec::new();
    reach(looker, from, from, total, false, gap, &mut found)?;
    Some(settle(found))
}

/// A visible child of `low..total`, guessed from how far the container is
/// scrolled and then looked for up and down from there, a quarter of a view at
/// a time. Goes on only while the rows do not say where they are; `seek` does
/// better when they do.
pub fn guess<F: FnMut(&[usize]) -> Vec<Look>>(looker: &mut Looker<'_, F>, share: Option<&(Vec<f64>, f64)>, low: usize, total: usize) -> Option<usize> {
    let (starts, shown) = share?;
    let (count, last) = (total as f64, total.checked_sub(1)?.max(low));
    let middles: Vec<usize> = starts.iter().map(|start| (((start + shown / 2.0) * count) as usize).clamp(low, last)).collect();
    let step = ((shown * count / 4.0) as usize).max(1);
    let mut indexes = (0..=total / step)
        .flat_map(|at| middles.iter().map(move |middle| (at, *middle)))
        .flat_map(|(at, middle)| [middle.checked_add(at * step), if at == 0 { None } else { middle.checked_sub(at * step) }])
        .flatten()
        .filter(|index| (low..total).contains(index));
    let mut batch = BATCH / 2;
    loop {
        let some: Vec<usize> = indexes.by_ref().take(batch).collect();
        let looks = looker.at(&some)?;
        if let Some(at) = looks.iter().position(|look| *look == Look::Visible) {
            return Some(some[at]);
        }
        if !looks.contains(&Look::Hidden(Place::Unknown)) {
            return None;
        }
        batch = BATCH_MAX;
    }
}

/// The first visible child of `low..total` by a 16-way search on rectangles,
/// for rows that come in order. `None` when most probed children have no place,
/// or when what the search leads to is not visible.
pub fn seek<F: FnMut(&[usize]) -> Vec<Look>>(looker: &mut Looker<'_, F>, low: usize, total: usize) -> Option<usize> {
    let (mut low, mut high) = (low, total);
    while high.saturating_sub(low) > BATCH {
        let step = (high - low).div_ceil(BATCH);
        let indexes: Vec<usize> = (low..high).step_by(step).collect();
        let looks = looker.at(&indexes)?;
        // The odd child may be gone, but most must say where they are.
        let lost = |look: &Look| matches!(look, Look::Header | Look::Hidden(Place::Unknown));
        if looks.iter().filter(|look| lost(look)).count() * 2 > looks.len() {
            return None;
        }
        match looks.iter().rposition(|look| *look == Look::Hidden(Place::Above)) {
            // The first child is not above the view, so it starts the search.
            None => high = low + 1,
            Some(at) => {
                let after = (at + 1..looks.len()).find(|after| !lost(&looks[*after]));
                high = after.map_or(high, |after| indexes[after] + 1);
                low = indexes[at] + 1;
            }
        }
    }
    // Rows clipped by something the view does not know of come first.
    for _ in 0..4 {
        let indexes: Vec<usize> = (low..total).take(BATCH * 2).collect();
        let looks = looker.at(&indexes)?;
        if let Some(at) = looks.iter().position(|look| *look == Look::Visible) {
            return Some(indexes[at]);
        }
        if indexes.is_empty() || looks.contains(&Look::Hidden(Place::Below)) {
            return None;
        }
        low += indexes.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list whose rows are seen through a window of `view` pixels.
    fn list(rects: Vec<Rect>, view: Bounds) -> impl Fn(&[usize]) -> Vec<Look> {
        let view = View { window: Some(view), screen: Some(view), share: None };
        move |indexes: &[usize]| {
            indexes
                .iter()
                .map(|index| {
                    let rect = Some(rects[*index]);
                    match view.place(rect, rect) {
                        Place::Within => Look::Visible,
                        place => Look::Hidden(place),
                    }
                })
                .collect()
        }
    }

    fn looker<F: FnMut(&[usize]) -> Vec<Look>>(look: F) -> Looker<'static, F> {
        Looker { look, left: Box::leak(Box::new(1000)) }
    }

    /// `count` rows of height 20 (and every seventh of 90) scrolled by `by`.
    fn uneven(count: usize, by: i32) -> Vec<Rect> {
        let mut top = -by;
        (0..count)
            .map(|index| {
                let height = if index % 7 == 0 { 90 } else { 20 };
                top += height;
                (0, top - height, 300, height)
            })
            .collect()
    }

    fn shown(rects: &[Rect], view: Bounds) -> Vec<usize> {
        let look = list(rects.to_vec(), view);
        (0..rects.len()).filter(|index| look(&[*index])[0] == Look::Visible).collect()
    }

    #[test]
    fn a_search_finds_exactly_the_rows_in_view() {
        let view = Bounds::new(0.0, 0.0, 300.0, 700.0);
        for count in [17, 40, 1000, 20_000] {
            let height: i32 = uneven(count, 0).iter().map(|rect| rect.3).sum();
            for by in [0, 5, height / 3, height / 2, height - 700] {
                let rects = uneven(count, by.max(0));
                let expected = shown(&rects, view);
                let mut looker = looker(list(rects, view));
                let hit = seek(&mut looker, 0, count).expect("a visible row");
                assert_eq!(around(&mut looker, hit, 0, count, 1), Some(expected), "{count} rows scrolled by {by}");
                assert!(*looker.left > 700, "{count} rows took {} looks", 1000 - *looker.left);
            }
        }
    }

    #[test]
    fn a_search_gives_up_instead_of_guessing() {
        let view = Bounds::new(0.0, 0.0, 300.0, 700.0);
        // GTK3: no rectangle for a hidden row.
        let blank = vec![(i32::MIN, i32::MIN, 300, 20); 500];
        assert_eq!(seek(&mut looker(list(blank, view)), 0, 500), None);
        // Everything above the view, or below it.
        let above = (0..500).map(|index| (0, -20_000 + index * 20, 300, 20)).collect();
        assert_eq!(seek(&mut looker(list(above, view)), 0, 500), None);
        let below = (0..500).map(|index| (0, 900 + index * 20, 300, 20)).collect();
        assert_eq!(seek(&mut looker(list(below, view)), 0, 500), None);
        // An empty list, and one past its budget.
        assert_eq!(seek(&mut looker(list(vec![], view)), 0, 0), None);
        let mut spent = Looker { look: list(uneven(500, 900), view), left: &mut 10 };
        assert_eq!(seek(&mut spent, 0, 500), None);
        // A reply that is short.
        assert_eq!(seek(&mut looker(|_: &[usize]| vec![]), 0, 500), None);
    }

    #[test]
    fn a_guess_finds_rows_that_do_not_say_where_they_are() {
        // GTK3's list box: only the visible rows have a rectangle.
        let view = Bounds::new(0.0, 0.0, 300.0, 700.0);
        for count in [40, 1000, 20_000] {
            let height: i32 = uneven(count, 0).iter().map(|rect| rect.3).sum();
            for by in [0, height / 3, height / 2, height - 700] {
                let rects = uneven(count, by);
                let expected = shown(&rects, view);
                let look = list(rects, view);
                let mut looker = looker(move |indexes: &[usize]| {
                    look(indexes).into_iter().map(|look| if look == Look::Visible { look } else { Look::Hidden(Place::Unknown) }).collect()
                });
                let share = (vec![f64::from(by) / f64::from(height)], 700.0 / f64::from(height));
                let hit = guess(&mut looker, Some(&share), 0, count).expect("a visible row");
                assert_eq!(around(&mut looker, hit, 0, count, 1), Some(expected), "{count} rows scrolled by {by}");
            }
        }
        // Nothing shows, nothing is known, or there is nothing.
        let blank = |indexes: &[usize]| vec![Look::Hidden(Place::Unknown); indexes.len()];
        assert_eq!(guess(&mut looker(blank), Some(&(vec![0.5], 0.1)), 3, 400), None);
        assert_eq!(guess(&mut looker(blank), Some(&(vec![0.5], 0.0001)), 0, 1_000_000), None);
        assert_eq!(guess(&mut looker(blank), None, 0, 400), None);
        assert_eq!(guess(&mut looker(blank), Some(&(vec![0.5], 0.1)), 0, 0), None);
    }

    #[test]
    fn positions_that_wrapped_around_are_put_back() {
        // GTK3, 5,000 rows of 21 pixels scrolled to the middle, as reported.
        let clip = Some(Bounds::new(0.0, 0.0, 1000.0, 700.0));
        assert_eq!(unwrap((0, 65_634, 985, 21)), (0, 98, 985, 21));
        assert_eq!(unwrap((0, 98, 985, 21)), (0, 98, 985, 21));
        assert_eq!(unwrap((i32::MIN, i32::MIN, 985, 21)), (i32::MIN, i32::MIN, 985, 21));
        let list = (0, 13_386, 985, 105_000);
        assert!(is_too_tall(list) && !is_too_tall((0, 0, 985, 700)));
        let view = View::of(Some(list), None, clip, true);
        assert_eq!(view.window, clip);
        let (starts, shown) = view.share.expect("taller than its view");
        assert_eq!(starts.iter().map(|start| (start * 5000.0).round() as i32).collect::<Vec<_>>(), [2483]);
        assert_eq!((shown * 5000.0).round() as i32, 33);
        // 20,000 rows: one start for every turn.
        let (starts, _) = View::of(Some((0, -13_042, 985, 420_000)), None, clip, true).share.expect("taller than its view");
        assert!(starts.len() == 7 && starts.iter().any(|start| (start * 20_000.0).round() as i32 == 9983), "{starts:?}");
    }

    #[test]
    fn a_wide_table_lists_the_visible_columns_of_every_row() {
        // 30 columns, of which 12 fit; hidden cells have no rectangle (GTK3).
        let look = |indexes: &[usize]| -> Vec<Look> {
            indexes
                .iter()
                .map(|index| {
                    let (row, column) = (index / 30, index % 30);
                    if (15..45).contains(&row) && (3..15).contains(&column) { Look::Visible } else { Look::Hidden(Place::Unknown) }
                })
                .collect()
        };
        let expected: Vec<usize> = (15 * 30..45 * 30).filter(|index| (3..15).contains(&(index % 30))).collect();
        let mut wide = Looker { look, left: &mut 5000 };
        assert_eq!(around(&mut wide, 30 * 30 + 5, 1, 60 * 30, 30), Some(expected.clone()));
        let first = expected[0];
        assert_eq!(onward(&mut wide, first + 1, 60 * 30, 30), Some(expected[1..].to_vec()));
    }

    /// Up to `BATCH` of them: a longer block cuts off what is past it, on
    /// whichever side of the hit it lies.
    #[test]
    fn hidden_rows_inside_the_view_do_not_end_it() {
        let look = |indexes: &[usize]| -> Vec<Look> {
            indexes
                .iter()
                .map(|index| match index {
                    105..=110 => Look::Hidden(Place::Unknown),
                    100..=130 => Look::Visible,
                    _ => Look::Hidden(Place::Unknown),
                })
                .collect()
        };
        let expected: Vec<usize> = (100..105).chain(111..131).collect();
        assert_eq!(around(&mut looker(look), 120, 0, 1000, 1), Some(expected));
    }

    #[test]
    fn row_headers_go_with_their_cells() {
        // Qt: header, cell, cell; every header claims to show.
        let look = |indexes: &[usize]| -> Vec<Look> {
            indexes
                .iter()
                .map(|index| match (index % 3, index / 3) {
                    (0, _) => Look::Header,
                    (_, 10..=12) => Look::Visible,
                    (_, 0..=9) => Look::Hidden(Place::Above),
                    _ => Look::Hidden(Place::Below),
                })
                .collect()
        };
        assert_eq!(around(&mut looker(look), 34, 0, 300, 2), Some((30..39).collect()));
        assert_eq!(seek(&mut looker(look), 0, 300), None, "a header has no place to search by");
    }

    #[test]
    fn places_come_from_whichever_coordinates_are_sound() {
        // Qt 5: the window at (460, 197); sizes in window coordinates are wrong.
        let view = View::of(Some((0, -197, 1460, 1094)), Some((460, 197, 1000, 700)), Some(Bounds::new(0.0, -197.0, 1460.0, 1094.0)), false);
        assert_eq!(view.place(Some((1, -196, 1444, -82)), Some((461, -295, 984, 17))), Place::Above);
        assert_eq!(view.place(Some((1, -196, 1444, 1125)), Some((461, 912, 984, 17))), Place::Below);
        assert_eq!(view.place(Some((1, -196, 1444, 500)), Some((1561, 300, 984, 17))), Place::Beside);
        // GTK4: screen coordinates are all zero.
        let view = View::of(Some((0, -700, 1000, 2100)), Some((0, 0, 1000, 2100)), Some(Bounds::new(0.0, 0.0, 1000.0, 700.0)), false);
        assert_eq!(view.place(Some((2, -698, 1000, 21)), Some((0, 0, 1000, 21))), Place::Above);
        assert_eq!(view.place(Some((2, 701, 1000, 21)), Some((0, 0, 1000, 21))), Place::Below);
        // GTK3: hidden rows have no place, and the hit test points are in the clip.
        let view = View::of(Some((0, -503, 1000, 2100)), Some((460, -306, 1000, 2100)), Some(Bounds::new(0.0, 0.0, 1000.0, 700.0)), false);
        assert_eq!(view.place(Some((i32::MIN, i32::MIN, 1000, 21)), Some((i32::MIN, i32::MIN, 1000, 21))), Place::Unknown);
        assert_eq!(view.points(false)[0], (480, 547));
        assert_eq!(view.points(true)[..2], [(480, 207), (480, 547)]);
        assert!(view.share.is_some_and(|(starts, shown)| (starts[0] - 503.0 / 2100.0).abs() < 1e-9 && (shown - 1.0 / 3.0).abs() < 1e-9));
        assert!(View::of(None, None, None, false).points(false).is_empty());
    }

    /// Sections of `size` rows, each under a header that sticks to the top.
    fn sections(size: usize, by: i32) -> impl Fn(&[usize]) -> Vec<Look> {
        move |indexes: &[usize]| {
            indexes
                .iter()
                .map(|index| {
                    let (top, last) = (*index as i32 * 20 - by, (index + size - 1) as i32 * 20 - by);
                    let top = if index % size == 0 && top < 0 { last.min(0) } else { top };
                    if top + 20 <= 0 {
                        Look::Hidden(Place::Above)
                    } else if top >= 700 {
                        Look::Hidden(Place::Below)
                    } else {
                        Look::Visible
                    }
                })
                .collect()
        }
    }

    #[test]
    fn a_header_that_sticks_does_not_stand_for_its_rows() {
        for size in [26, 41, 90] {
            for by in (0..39_000).step_by(130) {
                let look = sections(size, by);
                let rows: Vec<usize> = (0..2000).filter(|index| index % size != 0 && look(&[*index])[0] == Look::Visible).collect();
                let mut looker = looker(look);
                let hit = seek(&mut looker, 0, 2000).expect("a visible row");
                let found = around(&mut looker, hit, 0, 2000, 1).expect("rows");
                let found: Vec<usize> = found.into_iter().filter(|index| index % size != 0).collect();
                assert_eq!(found, rows, "sections of {size} scrolled by {by}");
                // And from the header itself.
                let stuck = by as usize / 20 / size * size;
                if sections(size, by)(&[stuck])[0] == Look::Visible {
                    let found = around(&mut looker, stuck, 0, 2000, 1).expect("rows");
                    assert!(rows.iter().all(|row| found.contains(row)), "from the header of {size} scrolled by {by}");
                }
            }
        }
    }
}
