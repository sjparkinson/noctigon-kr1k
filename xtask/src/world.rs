//! What the simulated chip sees, which is a script's scene plus the fuse bytes.

use kr1k::regs::{self, FUSE_MVSYSCFG, FUSE_MVSYSCFG_SINGLE, addr as reg};
use kr1k::selftest::{Faults, Fuses};
use kr1k::sensors::Channel;
use kr1k::testing::Scene;

use crate::updi::map;

pub use kr1k::testing::CALIBRATION;

pub const FUSE_BYTES: usize = 9;

/// The factory defaults (DS40002413B section 8.8.2).
pub const FACTORY_FUSES: [u8; FUSE_BYTES] = [0x00, 0x00, 0x00, 0xFF, 0xFF, 0xD0, 0x08, 0x00, 0x00];

const OSCCFG: usize = reg::FUSE_OSCCFG - reg::FUSE_WDTCFG;

/// One for each field `Fuses::ok` checks. What the real chip does with each at
/// reset isn't modelled, only how it reads.
pub const BAD_FUSES: [(usize, u8); 8] = [
    (reg::FUSE_WDTCFG, regs::WDT_PERIOD_8KCLK),
    (reg::FUSE_WDTCFG, regs::WDT_WINDOW_8CLK),
    (reg::FUSE_OSCCFG, regs::FUSE_CLKSEL_OSC32K),
    (
        reg::FUSE_SYSCFG0,
        regs::FUSE_UPDIPINCFG_GPIO | regs::FUSE_CRCSEL_CRC16,
    ),
    (
        reg::FUSE_SYSCFG0,
        regs::FUSE_UPDIPINCFG_UPDI | regs::FUSE_CRCSEL_CRC32,
    ),
    (reg::FUSE_SYSCFG1, 0),
    (reg::FUSE_CODESIZE, 0x20),
    (reg::FUSE_BOOTSIZE, 0x02),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct World {
    pub scene: Scene,
    pub fuses: [u8; FUSE_BYTES],
}

impl World {
    pub const NORMAL: Self = Self {
        scene: Scene::NORMAL,
        fuses: FACTORY_FUSES,
    };

    pub fn reading(&self, channel: Channel) -> u16 {
        self.scene.reading(channel)
    }

    /// `None` for a reserved byte, since the datasheet doesn't say how one reads.
    pub fn fuse(&self, addr: usize) -> Option<u8> {
        let offset = addr.checked_sub(usize::from(map::FUSES))?;
        reg::NAMES.iter().find(|&&(a, _)| a == addr)?;
        self.fuses.get(offset).copied()
    }

    /// What a script's `fault` means. OSCCFG 0x01 is the 32 kHz oscillator.
    pub const fn with_bad_fuse(mut self) -> Self {
        self.fuses[OSCCFG] = 0x01;
        self.scene.fault = true;
        self
    }

    pub fn faults(&self) -> Faults {
        let at = |addr| self.fuse(addr).unwrap_or(0xFF);
        let fuses = Fuses {
            wdtcfg: at(reg::FUSE_WDTCFG),
            bodcfg: at(reg::FUSE_BODCFG),
            osccfg: at(reg::FUSE_OSCCFG),
            syscfg0: at(reg::FUSE_SYSCFG0),
            syscfg1: at(reg::FUSE_SYSCFG1),
            codesize: at(reg::FUSE_CODESIZE),
            bootsize: at(reg::FUSE_BOOTSIZE),
        };
        Faults {
            fuses: !fuses.ok(),
            flash: self.scene.corrupt_flash,
            supply: !self.vddio2s(),
            ..Faults::NONE
        }
    }

    /// VDDIO2S always reads 1 then, and VDDIO2IF 0 (DS40002413B section 19.3.1).
    pub fn single_supply(&self) -> bool {
        let supply = self.fuse(reg::FUSE_SYSCFG1).unwrap_or(0xFF) & FUSE_MVSYSCFG;
        supply == FUSE_MVSYSCFG_SINGLE
    }

    pub fn vddio2s(&self) -> bool {
        self.single_supply() || self.scene.vddio2
    }
}

impl From<Scene> for World {
    fn from(scene: Scene) -> Self {
        let world = Self {
            scene,
            ..Self::NORMAL
        };
        if scene.fault {
            world.with_bad_fuse()
        } else {
            world
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kr1k::testing::{AdcFault, temperature_reading};

    #[test]
    fn factory_fuses_pass_and_a_bad_one_is_a_fault() {
        assert_eq!(World::NORMAL.faults(), Faults::NONE);
        assert!(World::NORMAL.with_bad_fuse().faults().fuses);
    }

    #[test]
    fn the_bad_fuses_are_each_wrong_alone_and_cover_every_byte_that_can_be() {
        let mut covered = [0u8; FUSE_BYTES];
        for (addr, value) in BAD_FUSES {
            let at = addr - reg::FUSE_WDTCFG;
            let mut world = World::NORMAL;
            world.fuses[at] = value;
            assert!(world.faults().fuses, "{addr:#06x} at {value:#04x}");
            covered[at] |= value ^ FACTORY_FUSES[at];
        }
        for at in 0..FUSE_BYTES {
            let wrong = (0..=u8::MAX).any(|value| {
                let mut world = World::NORMAL;
                world.fuses[at] = value;
                world.faults().fuses
            });
            assert_eq!(wrong, covered[at] != 0, "byte {at}");
        }
    }

    #[test]
    fn a_scripts_scene_is_the_same_world_and_finds_the_same_faults() {
        assert_eq!(World::from(Scene::NORMAL), World::NORMAL);
        let scene = Scene {
            cell: 295,
            kelvin: 353,
            fault: true,
            corrupt_flash: true,
            vddio2: false,
            adc: Some(AdcFault::Stuck(6140)),
        };
        let world = World::from(scene);
        assert_eq!(world.scene, scene);
        assert_eq!(world.faults(), scene.faults());
        assert!(world.faults().supply);
    }

    #[test]
    fn vddio2s_follows_vddio2_with_dual_supply_and_reads_1_with_single() {
        const SYSCFG1: usize = reg::FUSE_SYSCFG1 - reg::FUSE_WDTCFG;
        let mut world = World::NORMAL;
        assert!(world.vddio2s());
        assert!(!world.faults().supply);
        world.scene.vddio2 = false;
        assert!(!world.vddio2s());
        assert!(world.faults().supply);
        world.fuses[SYSCFG1] = FUSE_MVSYSCFG_SINGLE;
        assert!(world.vddio2s(), "single supply never says it's gone");
        assert!(!world.faults().supply);
    }

    #[test]
    fn fuses_read_by_address_and_the_reserved_byte_doesnt() {
        assert_eq!(World::NORMAL.fuse(reg::FUSE_BODCFG), Some(0x00), "BODCFG");
        assert_eq!(World::NORMAL.fuse(reg::FUSE_OSCCFG + 1), None, "reserved");
        assert_eq!(World::NORMAL.fuse(reg::FUSE_OSCCFG + 2), None, "reserved");
        let end = usize::from(map::FUSES) + FUSE_BYTES;
        assert_eq!(World::NORMAL.fuse(end), None, "past the end");
    }

    #[test]
    fn a_cell_and_a_temperature_read_as_the_library_expects() {
        let voltage = World::NORMAL.reading(Channel::Voltage);
        assert!(kr1k::battery::centivolts(voltage).abs_diff(380) <= 1);
        let temperature = World::NORMAL.reading(Channel::Temperature);
        assert_eq!(temperature, temperature_reading(Scene::NORMAL.kelvin));
    }
}
