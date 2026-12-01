//! No ATC lane change inside an underpass.
//!
//! TMAP names an underpass entrance as a guidance point (turn type 119). Past
//! it the car is between walls beside a solid line, while TMAP's next guidance
//! is already about the junction beyond: its lanes include the service road's,
//! so ATC asked for three lane changes and one began inside the underpass
//! (route 00000cfa segment 10, 북원로, 63 km/h, the driver steered back).
//!
//! The width between the model's road edges stays the same between the walls,
//! whichever lane the car is in, and opens where the service road joins; that
//! ends the hold (checked on five drives through 북원로 and two in Seoul).
use crate::types::DT;

/// TMAP guidance "지하차도 진입".
const UNDERPASS_ENTRY: i32 = 119;
/// The guidance changing this close to the entrance means the car passed it.
/// TMAP counts down in 15-20 m steps at 60 km/h.
const PASSED_M: f64 = 60.;
/// The approach narrows; the walls have closed in by here.
const SETTLE_M: f64 = 80.;
/// This much wider than between the walls: the road has opened.
const OPEN_M: f64 = 2.2;
const OPEN_FRAMES: u32 = 10;
const MAX_M: f64 = 1500.;
/// Smoothing of the width (frames).
const SMOOTH: f64 = 10.;

#[derive(Clone, Debug, Default)]
pub struct Underpass {
    /// Metres since the entrance while inside.
    inside: Option<f64>,
    /// The entrance guidance last seen: metres to it.
    entry: Option<f64>,
    smooth: Option<f64>,
    narrowest: f64,
    open: u32,
}

impl Underpass {
    pub fn holding(&self) -> bool {
        self.inside.is_some()
    }

    /// One model frame. `point` is TMAP's current guidance (turn type, metres),
    /// `None` without it; `width` the distance between the road edges beside
    /// the car.
    pub fn update(&mut self, point: Option<(i32, f64)>, v_ego: f64, width: f64) {
        let step = v_ego.max(0.) * DT;
        match point {
            Some((UNDERPASS_ENTRY, distance)) => self.entry = Some(distance),
            Some(_) => {
                if self
                    .entry
                    .take()
                    .is_some_and(|distance| distance <= PASSED_M)
                {
                    *self = Self {
                        inside: Some(0.),
                        ..Self::default()
                    };
                }
            }
            // A gap in the guidance: the entrance may be passed inside it.
            None => {
                self.entry = self
                    .entry
                    .map(|distance| distance - step)
                    .filter(|distance| *distance > -MAX_M);
            }
        }
        let Some(travelled) = &mut self.inside else {
            return;
        };
        *travelled += step;
        let travelled = *travelled;
        if width.is_finite() {
            let smooth = self
                .smooth
                .map_or(width, |last| last + (width - last) / SMOOTH);
            if self.smooth.is_none() || smooth < self.narrowest {
                self.narrowest = smooth;
            }
            self.smooth = Some(smooth);
            self.open = if travelled >= SETTLE_M && smooth > self.narrowest + OPEN_M {
                self.open + 1
            } else {
                0
            };
        }
        if self.open >= OPEN_FRAMES || travelled >= MAX_M {
            self.inside = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: f64 = 17.5; // 63 km/h

    fn drive(hold: &mut Underpass, metres: f64, point: Option<(i32, f64)>, width: f64) {
        for _ in 0..(metres / (V * DT)).ceil() as usize {
            hold.update(point, V, width);
        }
    }

    fn entered() -> Underpass {
        let mut hold = Underpass::default();
        hold.update(Some((119, 106.)), V, 14.);
        assert!(!hold.holding(), "before the entrance");
        hold.update(Some((119, 4.)), V, 14.);
        hold.update(Some((13, 727.)), V, 12.);
        assert!(hold.holding());
        drive(&mut hold, 70., Some((13, 700.)), 9.);
        hold
    }

    #[test]
    fn holds_between_the_walls_and_ends_where_the_service_road_joins() {
        let mut hold = entered();
        drive(&mut hold, 420., Some((13, 400.)), 7.4);
        drive(&mut hold, 60., Some((13, 300.)), 8.6);
        assert!(hold.holding(), "noise of 1.2 m between the walls");
        drive(&mut hold, 60., Some((13, 150.)), 11.6);
        assert!(!hold.holding(), "the road opened");
    }

    #[test]
    fn an_entrance_still_far_when_the_guidance_changes_was_not_passed() {
        let mut hold = Underpass::default();
        hold.update(Some((119, 515.)), V, 8.);
        hold.update(Some((123, 510.)), V, 8.);
        assert!(!hold.holding(), "rerouted onto the service road");
    }

    #[test]
    fn the_entrance_passed_during_a_guidance_gap_counts() {
        let mut hold = Underpass::default();
        hold.update(Some((119, 90.)), V, 8.);
        drive(&mut hold, 100., None, 8.);
        hold.update(Some((13, 700.)), V, 8.);
        assert!(hold.holding());
    }

    #[test]
    fn standing_still_inside_keeps_it() {
        let mut hold = entered();
        drive(&mut hold, 100., Some((13, 500.)), 7.4);
        for _ in 0..2000 {
            hold.update(Some((13, 400.)), 0., 7.6);
        }
        assert!(hold.holding());
    }

    #[test]
    fn it_ends_after_a_while_without_an_opening() {
        let mut hold = entered();
        drive(&mut hold, MAX_M, Some((13, 5000.)), 7.4);
        assert!(!hold.holding());
    }
}
