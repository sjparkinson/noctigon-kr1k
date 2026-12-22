//! The torch on a cell that sags under load. The cell is a resting voltage
//! behind a resistance, and the driver draws constant power. None of it is
//! measured, on this torch or its cell.

extern crate std;

use super::*;
use crate::battery::{COLLAPSE_BELOW, LIGHT_FROM, OFF_BELOW, RECOVER_AT, RESTED_AT};
use crate::ramp::{CEILING, TOP};
use crate::testing::{Rig, Rng, Scene};
use crate::ui::FLOOR;
use std::vec::Vec;

/// The stock firmware's 32 W build at a guessed 90 %.
const WATTS: f64 = 32.0 / 0.9;

const SECOND: u32 = TICKS_PER_SECOND as u32;

#[derive(Clone, Copy, Debug)]
struct Cell {
    /// Volts at rest.
    rest: f64,
    ohms: f64,
    /// The part of `ohms` that takes ten seconds to show.
    slow: f64,
    sunk: f64,
    /// Volts of `rest` lost per amp second, and per second whatever the load.
    drain: (f64, f64),
    /// Kelvin at the MCU over 25 °C per watt drawn, once it's warmed through.
    heat: f64,
    /// Centivolts either way on every reading.
    noise: u16,
}

impl Cell {
    fn new(centivolts: u16, milliohms: u16) -> Self {
        Self {
            rest: f64::from(centivolts) / 100.0,
            ohms: f64::from(milliohms) / 1000.0,
            slow: 0.0,
            sunk: 0.0,
            drain: (0.0, 0.0),
            heat: 0.0,
            noise: 0,
        }
    }

    /// Half the voltage behind the resistance once it can't give the power,
    /// which is where it gives the most.
    fn tick(&mut self, watts: f64) -> f64 {
        let second = f64::from(SECOND);
        let behind = self.rest - self.sunk;
        let left = behind * behind - 4.0 * self.ohms * (1.0 - self.slow) * watts;
        let volts = behind.midpoint(left.max(0.0).sqrt());
        let amps = watts / volts;
        self.sunk += (amps * self.ohms * self.slow - self.sunk) / (10.0 * second);
        self.rest -= (self.drain.0 * amps + self.drain.1) / second;
        volts
    }
}

fn watts(output: Output) -> f64 {
    let thousands = |output: Output| f64::from((output.modelled() / 1000) as u32);
    WATTS * thousands(output) / thousands(TOP)
}

struct Run {
    rig: Rig,
    cell: Cell,
    rng: Rng,
    warmth: f64,
    levels: Vec<u8>,
    volts: Vec<f64>,
}

impl Run {
    fn new(cell: Cell) -> Self {
        Self {
            rig: Rig::default(),
            cell,
            rng: Rng::new(1),
            warmth: 0.0,
            levels: Vec::new(),
            volts: Vec::new(),
        }
    }

    fn ticks(&mut self, pressed: bool, ticks: u32) -> &mut Self {
        for _ in 0..ticks {
            let watts = watts(self.rig.output());
            let volts = self.cell.tick(watts);
            self.warmth += (self.cell.heat * watts - self.warmth) / f64::from(60 * SECOND);
            let noise = self.rng.between(0, 2 * self.cell.noise);
            let scene = Scene {
                cell: (volts * 100.0).round() as u16 + noise - self.cell.noise,
                kelvin: (298.0 + self.warmth).round() as u16,
                ..Scene::NORMAL
            };
            self.rig.tick_in(pressed, &scene);
            self.levels.push(self.rig.level());
            self.volts.push(volts);
        }
        self
    }

    fn click(&mut self) -> &mut Self {
        self.ticks(true, 5).ticks(false, 25)
    }

    /// Rests, then ramps to the top or as far as the cell allows, `late`
    /// ticks further into the round of readings.
    fn ramp(&mut self, late: u32) -> &mut Self {
        self.ticks(false, 2 * SECOND)
            .click()
            .ticks(false, late)
            .ticks(true, 3 * SECOND)
    }

    fn until_off(&mut self, seconds: u32) -> &mut Self {
        for _ in 0..seconds * SECOND {
            if self.rig.level() == 0 {
                break;
            }
            self.ticks(false, 1);
        }
        self
    }

    fn went_dark(&self) -> bool {
        let lit = self.levels.iter().skip_while(|&&level| level == 0);
        lit.copied().any(|level| level == 0)
    }

    fn last_lit(&self) -> u8 {
        let lit = self.levels.iter().rev().find(|&&level| level > 0);
        lit.copied().unwrap_or(0)
    }

    /// The most ticks in a row lit and reading under the collapse threshold.
    fn longest_low(&self) -> usize {
        let floor = (f64::from(COLLAPSE_BELOW) - 0.5) / 100.0;
        let lit: Vec<(u8, f64)> = self
            .levels
            .iter()
            .copied()
            .zip(self.volts.clone())
            .collect();
        lit.split(|&(level, volts)| level == 0 || volts >= floor)
            .map(<[_]>::len)
            .max()
            .unwrap_or(0)
    }
}

/// Times the light turned from rising to falling or back.
fn turns(levels: &[u8]) -> usize {
    let moves: Vec<bool> = levels
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .map(|pair| pair[1] > pair[0])
        .collect();
    moves.windows(2).filter(|pair| pair[0] != pair[1]).count()
}

fn sweep(centivolts: std::ops::RangeInclusive<u16>, mut each: impl FnMut(Cell, &str)) {
    for centivolts in centivolts.step_by(5) {
        for milliohms in (30..=100).step_by(5) {
            for slow in [0.0, 0.5] {
                let cell = Cell {
                    slow,
                    ..Cell::new(centivolts, milliohms)
                };
                let what = std::format!("{centivolts} cV, {milliohms} mOhm, {slow} slow");
                each(cell, &what);
            }
        }
    }
}

#[test]
fn ramping_to_the_top_settles_where_the_cell_can_hold_it() {
    let (mut held_down, mut at_the_top) = (0, 0);
    sweep(LIGHT_FROM..=420, |cell, what| {
        for late in (0..16).step_by(5) {
            let mut run = Run::new(cell);
            let from = run.ramp(late).levels.len();
            run.ticks(false, 180 * SECOND);
            assert!(!run.went_dark(), "{what}, {late}: went dark");
            assert_eq!(run.longest_low(), 0, "{what}, {late}: under 2.80 V");
            let turns = turns(&run.levels[from..]);
            assert!(turns <= 1, "{what}, {late}: {turns} turns");
            let settled = run.levels.len() - 30 * SECOND as usize;
            let end = run.rig.level();
            assert!(
                run.levels[settled..].iter().all(|&level| level == end),
                "{what}, {late}: still moving"
            );
            let volts = run.volts[settled..].iter().copied().fold(5.0, f64::min);
            assert!(volts * 100.0 >= f64::from(OFF_BELOW), "{what}: {volts} V");
            // No lower than it has to be, give or take a step back up.
            let spare = f64::from(RECOVER_AT + 1) / 100.0;
            assert!(
                end == CEILING || volts <= spare,
                "{what}, {late}: only {end} at {volts} V"
            );
            held_down += u32::from(end < CEILING);
            at_the_top += u32::from(end == CEILING);
            run.click().ticks(false, 2 * SECOND).ticks(true, SECOND);
            assert_eq!(run.rig.level(), FLOOR, "{what}, {late}: refused the floor");
        }
    });
    assert!(held_down > 0 && at_the_top > 0);
}

#[test]
fn a_cell_that_reads_two_centivolts_either_way_doesnt_hunt() {
    for milliohms in [45, 60, 80, 100] {
        for centivolts in (310..=400).step_by(10) {
            let mut run = Run::new(Cell {
                noise: 2,
                ..Cell::new(centivolts, milliohms)
            });
            let settled = run.ramp(0).ticks(false, 60 * SECOND).levels.len();
            run.ticks(false, 120 * SECOND);
            let what = std::format!("{centivolts} cV, {milliohms} mOhm");
            assert!(!run.went_dark(), "{what}");
            assert_eq!(run.longest_low(), 0, "{what}");
            assert_eq!(turns(&run.levels[settled..]), 0, "{what}");
        }
    }
}

#[test]
fn a_cell_draining_at_the_top_steps_down_all_the_way_to_flat() {
    for milliohms in (30..=100).step_by(10) {
        for (heat, most_turns) in [(0.0, 0), (1.6, 2)] {
            let mut run = Run::new(Cell {
                slow: 0.5,
                drain: (0.0003, 0.0005),
                heat,
                ..Cell::new(420, milliohms)
            });
            let from = run.ramp(0).levels.len();
            run.until_off(1800);
            let what = std::format!("{milliohms} mOhm, {heat} K/W");
            assert_eq!(run.rig.level(), 0, "{what}: never went out");
            assert_eq!(run.rig.health(), Health::Flat, "{what}");
            assert_eq!(run.last_lit(), FLOOR, "{what}: not faded out");
            assert!(run.cell.rest < 3.0, "{what}: {} V at rest", run.cell.rest);
            assert_eq!(run.longest_low(), 0, "{what}");
            let turns = turns(&run.levels[from..]);
            assert!(turns <= most_turns, "{what}: {turns} turns");
            run.ticks(false, 2 * SECOND).ticks(true, SECOND);
            assert_eq!(run.rig.level(), 0, "{what}: lit again");
        }
    }
}

#[test]
fn a_cell_that_dies_with_the_light_on_ends_off() {
    for milliohms in [30, 60, 100] {
        for volts_a_second in [0.05, 0.2, 1.0, 5.0, 20.0] {
            let mut run = Run::new(Cell::new(400, milliohms));
            run.ramp(0).ticks(false, 10 * SECOND);
            run.cell.drain.1 = volts_a_second;
            let seconds = (run.cell.rest - 2.0) / volts_a_second;
            run.ticks(false, (seconds * f64::from(SECOND)) as u32);
            run.cell.drain.1 = 0.0;
            run.ticks(false, 2 * SECOND);
            let what = std::format!("{milliohms} mOhm, {volts_a_second} V/s");
            assert_eq!(run.rig.level(), 0, "{what}");
            assert_eq!(run.rig.health(), Health::Flat, "{what}");
            // Out on the sixth tick of a collapse at the latest.
            let low = run.longest_low();
            assert!(low <= 5, "{what}: {low} ticks under 2.80 V");
            run.ticks(true, SECOND);
            assert_eq!(run.rig.level(), 0, "{what}: lit again");
        }
    }
}

/// A cell at the top whose resistance jumps to a level it collapses at.
fn collapsed(centivolts: u16) -> Run {
    let mut run = Run::new(Cell::new(centivolts, 30));
    run.ramp(0).ticks(false, 2 * SECOND);
    assert!(run.rig.level() > 100, "{centivolts} cV");
    run.cell.ohms = 0.12;
    run.ticks(false, SECOND);
    assert_eq!(run.rig.level(), 0, "{centivolts} cV: no collapse");
    assert!(run.longest_low() <= 5, "{centivolts} cV");
    run
}

#[test]
fn a_cell_that_collapses_but_rests_well_lights_again_and_holds_what_it_can() {
    for centivolts in (RESTED_AT..=360).step_by(5) {
        let mut run = collapsed(centivolts);
        run.ticks(true, SECOND);
        assert_eq!(run.rig.level(), FLOOR, "{centivolts} cV: refused the floor");
        run.levels.clear();
        run.ticks(false, SECOND).ticks(true, 3 * SECOND);
        run.ticks(false, 120 * SECOND);
        assert!(!run.went_dark(), "{centivolts} cV: went dark again");
        assert!(run.rig.level() > FLOOR, "{centivolts} cV");
    }
}

#[test]
fn a_cell_that_collapses_and_rests_lower_stays_off() {
    for centivolts in (310..RESTED_AT).step_by(5) {
        let mut run = collapsed(centivolts);
        for _ in 0..5 {
            run.ticks(false, SECOND).ticks(true, SECOND);
            assert_eq!(run.rig.level(), 0, "{centivolts} cV");
        }
    }
}

#[test]
fn a_cell_that_keeps_collapsing_gets_two_goes() {
    let mut run = collapsed(350);
    run.cell.ohms = 0.03;
    run.click();
    assert!(run.rig.level() > 0);
    run.cell.ohms = 2.0;
    run.ticks(false, SECOND);
    assert_eq!(run.rig.level(), 0);
    run.cell.ohms = 0.03;
    for _ in 0..5 {
        run.ticks(false, SECOND).ticks(true, SECOND);
        assert_eq!(run.rig.level(), 0);
    }
}

#[test]
fn a_cell_resting_under_3_volts_never_lights() {
    sweep(250..=LIGHT_FROM - 5, |cell, what| {
        let mut run = Run::new(cell);
        run.ramp(0);
        assert!(run.levels.iter().all(|&level| level == 0), "{what}");
    });
}
