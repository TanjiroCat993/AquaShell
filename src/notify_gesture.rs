//! Input arbitration for a single banner stack. Distances are always in DIPs.
use std::ops::Sub;
#[derive(Clone, Copy)]
pub struct Point(pub f32, pub f32);
impl Sub for Point {
    type Output = Point;
    fn sub(self, rhs: Self) -> Self { Point(self.0 - rhs.0, self.1 - rhs.1) }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part { Body, Close }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Input { Mouse, Touch(u16) }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End { Cancel, Open, Dismiss }
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode { Tap, Drag, Cancelled }
pub const CLOSE_FROM_RIGHT: f32 = 19.0;
pub const CLOSE_FROM_TOP: f32 = 17.0;
const CLOSE_HIT_HALF: f32 = 14.0;
pub fn part_at(width: f32, relative: Point) -> Part {
    if (relative.0 - (width - CLOSE_FROM_RIGHT)).abs() <= CLOSE_HIT_HALF
        && (relative.1 - CLOSE_FROM_TOP).abs() <= CLOSE_HIT_HALF { Part::Close } else { Part::Body }
}
const SLOP: f32 = 7.0;
const SWIPE: f32 = 64.0;
#[derive(Clone, Copy)]
pub struct Press {
    pub id: u64,
    pub input: Input,
    pub start_slide: f32,
    start: Point,
    part: Part,
    mode: Mode,
}
impl Press {
    pub fn new(id: u64, input: Input, part: Part, start: Point, start_slide: f32) -> Self {
        Self { id, input, start_slide, part, start, mode: Mode::Tap }
    }
    pub fn movement(&mut self, pos: Point) -> Option<f32> {
        let Point(dx, dy) = pos - self.start;
        if self.mode == Mode::Tap && dx.hypot(dy) >= SLOP {
            self.mode = if dx > 0.0 && dx >= 1.25 * dy.abs() { Mode::Drag } else { Mode::Cancelled };
        }
        (self.mode == Mode::Drag).then_some(dx.max(0.0))
    }
    pub fn finish(mut self, pos: Point, hit: Option<(u64, Part)>) -> End {
        // WM_*UP can contain a newer position than the last move.
        let dx = self.movement(pos);
        match self.mode {
            Mode::Drag if dx.unwrap_or(0.0) >= SWIPE => End::Dismiss,
            Mode::Tap if hit == Some((self.id, self.part)) => match self.part {
                Part::Body => End::Open, Part::Close => End::Dismiss,
            },
            _ => End::Cancel,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn press(part: Part) -> Press { Press::new(17, Input::Mouse, part, Point(10.,10.), 1.) }
    const BODY: Option<(u64, Part)> = Some((17, Part::Body));
    const CLOSE: Option<(u64, Part)> = Some((17, Part::Close));
    #[test] fn click_and_jitter_open_only_same_body() {
        assert_eq!(press(Part::Body).finish(Point(12.,12.), BODY), End::Open);
        assert_eq!(press(Part::Body).finish(Point(12.,12.), CLOSE), End::Cancel);
    }
    #[test] fn close_does_not_activate() {
        assert_eq!(press(Part::Close).finish(Point(10.,10.), CLOSE), End::Dismiss);
        assert_eq!(press(Part::Close).finish(Point(10.,10.), BODY), End::Cancel);
    }
    #[test] fn never_retarget_reordered_stack() {
        assert_eq!(press(Part::Body).finish(Point(10.,10.), Some((42, Part::Body))), End::Cancel);
    }
    #[test] fn outside_release_is_not_a_click() {
        assert_eq!(press(Part::Body).finish(Point(10.,10.), None), End::Cancel);
    }
    #[test] fn drag_below_threshold_returns_without_open() {
        assert_eq!(press(Part::Body).finish(Point(73.,14.), BODY), End::Cancel);
    }
    #[test] fn drag_can_finish_outside_with_no_intermediate_moves() {
        assert_eq!(press(Part::Body).finish(Point(74.,14.), None), End::Dismiss);
    }
    #[test] fn dragging_back_never_restores_a_tap() {
        let mut p = press(Part::Body); assert_eq!(p.movement(Point(90.,11.)), Some(80.));
        assert_eq!(p.finish(Point(10.,10.), BODY), End::Cancel);
    }
    #[test] fn left_and_vertical_never_activate() {
        for pt in [Point(1.,10.), Point(10.,19.), Point(15.,17.)] {
            let mut p = press(Part::Body); assert_eq!(p.movement(pt), None);
            assert_eq!(p.finish(Point(90.,10.), BODY), End::Cancel);
        }
    }
    #[test] fn touch_and_mouse_share_geometry() {
        let p = Press::new(17, Input::Touch(4), Part::Body, Point(110.,110.), 1.);
        assert_eq!(p.finish(Point(174.,111.), None), End::Dismiss);
    }
    #[test] fn close_target_in_dips() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let (x,y) = (341.0 * scale, 17.0 * scale);
            assert_eq!(part_at(360.,Point(x / scale,y / scale)), Part::Close);
            assert_eq!(part_at(360.,Point(310.,17.)), Part::Body);
            assert_eq!(part_at(360.,Point(341.,40.)), Part::Body);
        }
    }
}
