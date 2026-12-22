//! Checks on the linked firmware that no compiler or linker error would
//! catch. Opcode encodings are from Microchip's AVR Instruction Set Manual.

#![expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) says an item is for other xtask modules, which pub inside a private module hides"
)]

use kr1k::regs::{VECTORS, addr};

use crate::avr::{io_address, is_two_words, long_target};
use crate::elf::{DATA_SPACE, Elf, RAM, Segment};
use crate::int;
use crate::updi::map;

/// An I/O address, which on this chip is the same number as the data-space one.
const CPU_CCP: u16 = int::u16_of(addr::CPU_CCP);

const MAPPED_FLASH: u32 = int::u32_from_u16(map::FLASH);
const FLASH_SIZE: u32 = int::u32_of(map::FLASH_SIZE);
const TABLE_END: u32 = int::u32_of(VECTORS * 4);
/// `eor Rd, Rr` is 0010 01rd dddd rrrr.
const EOR_R1_R1: u16 = 0x2411;

pub fn check(elf: &Elf) -> Result<(), String> {
    memory(elf)?;
    let text = elf.section(".text").ok_or("no .text section")?;
    let image = elf.flash_image();
    let text = usize::try_from(text.start)
        .ok()
        .zip(usize::try_from(text.end).ok())
        .and_then(|(start, end)| image.get(start..end))
        .ok_or(".text isn't in the flash image")?;
    protected_writes(text)?;
    sleeps(text)?;
    no_panics(elf.symbols())
}

/// Substrings of the symbols this nightly emits for panic machinery, which
/// LTO drops while nothing reaches it.
const PANIC_PATTERNS: [&str; 2] = ["panic", "begin_unwind"];

pub(crate) fn no_panics<'a>(symbols: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
    let found: Vec<&str> = symbols
        .into_iter()
        .filter(|name| PANIC_PATTERNS.iter().any(|p| name.contains(p)))
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the firmware links panic machinery ({}), so something in it can panic and reach hw::halt. \
         Find the caller with `llvm-objdump -d target/avr-none/release/kr1k.elf` (the llvm tools \
         are under ~/.rustup/toolchains/<nightly>/lib/rustlib/*/bin/) or the avr-codegen agent",
        found.join(", ")
    ))
}

pub fn memory(elf: &Elf) -> Result<(), String> {
    all_in_flash(elf.left_out())?;
    apart(elf.segments())?;

    let symbol = |name| elf.require(name);
    let reset = symbol("__reset")?;
    if elf.entry() != reset {
        return Err(format!(
            "entry point is {:#06x}, but __reset is at {reset:#06x}",
            elf.entry()
        ));
    }

    let image = elf.flash_image();
    vectors(
        &image,
        reset,
        symbol("__unhandled_interrupt")?,
        symbol("__halt")?,
    )?;

    let ram_layout = Ram {
        data_start: symbol("__data_start")?,
        data_end: symbol("__data_end")?,
        bss_start: symbol("__bss_start")?,
        bss_end: symbol("__bss_end")?,
        data_load: symbol("__data_load")?,
    };
    ram(&ram_layout, elf.segments())?;
    mapped(elf.segments())
}

fn all_in_flash(left_out: &[u32]) -> Result<(), String> {
    left_out.first().map_or(Ok(()), |paddr| {
        Err(format!(
            "a segment loads at {paddr:#08x}, which is data space rather than flash, so its \
             bytes would be left out of the image"
        ))
    })
}

fn apart(segments: &[Segment]) -> Result<(), String> {
    let mut loads: Vec<_> = segments.iter().map(|s| (s.paddr, s.data.len())).collect();
    loads.sort_unstable();
    for (&(first, len), &(second, _)) in loads.iter().zip(loads.iter().skip(1)) {
        if usize::try_from(second.abs_diff(first)).is_ok_and(|between| between < len) {
            return Err(format!(
                "the segments at flash {first:#06x} ({len} bytes) and {second:#06x} overlap"
            ));
        }
    }
    Ok(())
}

fn vectors(image: &[u8], reset: u32, unhandled: u32, halt: u32) -> Result<(), String> {
    for (slot, at) in (0..VECTORS * 4).step_by(4).enumerate() {
        let target = jmp_target(image, at)
            .ok_or_else(|| format!("vector {slot} at {at:#06x} isn't a jmp"))?;
        if slot == 0 && target != reset {
            return Err(format!(
                "the reset vector jumps to {target:#06x}, but __reset is at {reset:#06x}"
            ));
        }
        if !is_after_table(image, target) {
            return Err(format!(
                "vector {slot} jumps to {target:#06x}, outside the code after the table"
            ));
        }
    }
    let at = usize::try_from(unhandled).ok();
    if at.and_then(|at| word(image, at)) != Some(EOR_R1_R1) {
        return Err(format!(
            "__unhandled_interrupt at {unhandled:#06x} doesn't start with `eor r1, r1`"
        ));
    }
    let target = at
        .and_then(|at| jmp_target(image, at.checked_add(2)?))
        .ok_or_else(|| {
            format!("__unhandled_interrupt at {unhandled:#06x} doesn't `jmp` after clearing r1")
        })?;
    if !is_after_table(image, target) || target != halt {
        return Err(format!(
            "__unhandled_interrupt jumps to {target:#06x}, but hw::halt is at {halt:#06x}"
        ));
    }
    Ok(())
}

fn is_after_table(image: &[u8], target: u32) -> bool {
    target >= TABLE_END && usize::try_from(target).is_ok_and(|target| target < image.len())
}

struct Ram {
    data_start: u32,
    data_end: u32,
    bss_start: u32,
    bss_end: u32,
    /// A data-space address in the mapped-flash window, not an ELF one.
    data_load: u32,
}

fn ram(r: &Ram, segments: &[Segment]) -> Result<(), String> {
    let order = [
        (RAM.start, "the start of SRAM"),
        (r.data_start, "__data_start"),
        (r.data_end, "__data_end"),
        (r.bss_start, "__bss_start"),
        (r.bss_end, "__bss_end"),
        (RAM.end, "the end of SRAM"),
    ];
    for (&(a, a_name), &(b, b_name)) in order.iter().zip(order.iter().skip(1)) {
        if a > b {
            return Err(format!("{a_name} ({a:#08x}) is after {b_name} ({b:#08x})"));
        }
    }

    let len = r.data_end.abs_diff(r.data_start);
    let Some(rest) = len.checked_sub(1) else {
        return Ok(());
    };
    let window = MAPPED_FLASH..MAPPED_FLASH + FLASH_SIZE;
    let last = r.data_load.checked_add(rest);
    if !window.contains(&r.data_load) || !last.is_some_and(|last| window.contains(&last)) {
        return Err(format!(
            "__data_load ({:#06x}) isn't in the mapped-flash window",
            r.data_load
        ));
    }
    let data = segments
        .iter()
        .find(|s| s.vaddr == r.data_start)
        .ok_or("no loadable segment holds .data's initial values")?;
    if data.paddr.checked_add(MAPPED_FLASH) != Some(r.data_load)
        || u32::try_from(data.data.len()) != Ok(len)
    {
        return Err(format!(
            "__data_load is {:#06x}, but .data's {} bytes are at flash {:#06x} ({} bytes)",
            r.data_load,
            len,
            data.paddr,
            data.data.len()
        ));
    }
    Ok(())
}

fn mapped(segments: &[Segment]) -> Result<(), String> {
    let elf_window = DATA_SPACE + MAPPED_FLASH;
    for s in segments {
        let expected = if s.vaddr < DATA_SPACE {
            s.paddr
        } else if (elf_window..elf_window + FLASH_SIZE).contains(&s.vaddr) {
            s.paddr.checked_add(elf_window).ok_or_else(|| {
                format!("segment at flash {:#06x} is past the end of flash", s.paddr)
            })?
        } else {
            continue;
        };
        if s.vaddr != expected {
            return Err(format!(
                "segment at flash {:#06x} is linked at {:#08x}, expected {expected:#08x}",
                s.paddr, s.vaddr
            ));
        }
    }
    Ok(())
}

/// The chip only accepts a protected write within four instructions of the
/// key. This insists on the next one, as `hw::protected_write` emits it.
fn protected_writes(text: &[u8]) -> Result<usize, String> {
    let mut found = 0_usize;
    for (at, w, after) in instructions(text) {
        if out_address(w) == Some(CPU_CCP) {
            if !after.is_some_and(is_st_z) {
                return Err(format!(
                    "the CCP unlock at {at:#06x} isn't followed by `st Z`"
                ));
            }
            found = found.saturating_add(1);
        }
    }
    if found == 0 {
        return Err("no CCP unlock in .text, but hw::init should set the clock through one".into());
    }
    Ok(found)
}

/// `sei` is 1001 0100 0111 1000 and `sleep` 1001 0101 1000 1000.
const SEI: u16 = 0x9478;
const SLEEP: u16 = 0x9588;
/// `rjmp k` is 1100 kkkk kkkk kkkk, here with k at -2, the word before it.
const RJMP_TO_THE_SLEEP_BEFORE: u16 = 0xCFFE;

fn sleeps(text: &[u8]) -> Result<usize, String> {
    let (mut found, mut before) = (0_usize, None);
    for (at, w, after) in instructions(text) {
        if w == SLEEP {
            let for_good = after == Some(RJMP_TO_THE_SLEEP_BEFORE);
            if before != Some(SEI) && !for_good {
                return Err(format!(
                    "the `sleep` at {at:#06x} doesn't follow `sei`, so an interrupt that lands \
                     between them is slept through"
                ));
            }
            found = found.saturating_add(1);
        }
        before = Some(w);
    }
    if found == 0 {
        return Err("no `sleep` in .text, but hw::wait_for_tick should have one".into());
    }
    Ok(found)
}

fn instructions(text: &[u8]) -> impl Iterator<Item = (usize, u16, Option<u16>)> {
    let mut words = text
        .as_chunks()
        .0
        .iter()
        .zip((0..).step_by(2))
        .map(|(&pair, at)| (at, u16::from_le_bytes(pair)))
        .peekable();
    std::iter::from_fn(move || {
        let (at, w) = words.next()?;
        let after = words.peek().map(|&(_, after)| after);
        if is_two_words(w) {
            words.next();
        }
        Some((at, w, after))
    })
}

pub(crate) fn word(bytes: &[u8], at: usize) -> Option<u16> {
    let pair = bytes.get(at..)?.first_chunk()?;
    Some(u16::from_le_bytes(*pair))
}

/// `jmp k` is 1001 010k kkkk 110k, then the low 16 bits of k, a word address.
/// Returns a byte address.
pub(crate) fn jmp_target(image: &[u8], at: usize) -> Option<u32> {
    let &[a, b, c, d] = image.get(at..)?.first_chunk()?;
    let (w0, w1) = (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]));
    if w0 & 0xFE0E != 0x940C {
        return None;
    }
    long_target(w0, w1).checked_mul(2)
}

/// `out A, Rr` is 1011 1AAr rrrr AAAA.
fn out_address(w: u16) -> Option<u16> {
    (w & 0xF800 == 0xB800).then_some(io_address(w))
}

/// `st Z, Rr` is 1000 001r rrrr 0000.
const fn is_st_z(w: u16) -> bool {
    w & 0xFE0F == 0x8200
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avr::asm::{NOP, RETI, bytes, jmp};

    const OUT_CCP_R24: u16 = 0xBF84;
    const ST_Z_R25: u16 = 0x8390;

    const UNHANDLED: u32 = 0x90;
    const RESET: u32 = 0x96;
    const HALT_AT: u32 = 0x98;

    fn clear_r1_and_jump(to: u32) -> [u16; 3] {
        let [w0, w1] = jmp(to);
        [EOR_R1_R1, w0, w1]
    }

    fn clear_r1_and_halt() -> [u16; 3] {
        clear_r1_and_jump(HALT_AT)
    }

    fn image_with(table: impl Fn(usize) -> [u16; 2], unhandled: [u16; 3]) -> Vec<u8> {
        let mut words: Vec<u16> = (0..VECTORS).flat_map(table).collect();
        words.extend(unhandled);
        words.extend([NOP, NOP]);
        bytes(words)
    }

    fn image(table: impl Fn(usize) -> [u16; 2]) -> Vec<u8> {
        image_with(table, clear_r1_and_halt())
    }

    fn standard(slot: usize) -> [u16; 2] {
        jmp(if slot == 0 { RESET } else { UNHANDLED })
    }

    #[test]
    fn decodes_jmp_across_the_whole_address_range() {
        for addr in [0, 0x90, 0x7FFE, 0x2_0000, 0x7F_FFFE] {
            assert_eq!(jmp_target(&bytes(jmp(addr)), 0), Some(addr));
        }
        assert_eq!(jmp_target(&bytes([0x940E, 0]), 0), None, "call, not jmp");
    }

    #[test]
    fn accepts_a_well_formed_vector_table() {
        assert_eq!(vectors(&image(standard), RESET, UNHANDLED, HALT_AT), Ok(()));
    }

    #[test]
    fn rejects_a_reset_vector_pointing_elsewhere() {
        let img = image(|_| jmp(UNHANDLED));
        let err = vectors(&img, RESET, UNHANDLED, HALT_AT).unwrap_err();
        assert!(err.contains("reset vector"), "{err}");
    }

    #[test]
    fn rejects_a_short_table() {
        let mut img = image(standard);
        img.drain(..4);
        assert!(vectors(&img, RESET - 4, UNHANDLED - 4, HALT_AT - 4).is_err());
    }

    #[test]
    fn rejects_a_vector_into_the_table_or_past_the_image() {
        for bad in [0x10, 0x8C, 0x9A, 0x1000] {
            let img = image(|slot| if slot == 5 { jmp(bad) } else { standard(slot) });
            let err = vectors(&img, RESET, UNHANDLED, HALT_AT).unwrap_err();
            assert!(err.contains("vector 5"), "{bad:#x}: {err}");
        }
    }

    #[test]
    fn the_table_is_four_bytes_a_vector() {
        assert_eq!(VECTORS * 4, 0x90, "the AVR32DD20 has 36 vectors");
        for good in [0x90, 0x98] {
            let img = image(|slot| if slot == 5 { jmp(good) } else { standard(slot) });
            let checked = vectors(&img, RESET, UNHANDLED, HALT_AT);
            assert_eq!(checked, Ok(()), "{good:#x}");
        }
    }

    #[test]
    fn rejects_a_halt_that_is_not_in_the_code_after_the_table() {
        for bad in [0x10, 0x8C, 0x9A, 0x1000] {
            let img = image_with(standard, clear_r1_and_jump(bad));
            let err = vectors(&img, RESET, UNHANDLED, bad).unwrap_err();
            assert!(err.contains("hw::halt is at"), "{bad:#x}: {err}");
        }
        let img = image_with(standard, clear_r1_and_jump(0x90));
        assert_eq!(vectors(&img, RESET, UNHANDLED, 0x90), Ok(()));
    }

    #[test]
    fn rejects_an_unhandled_interrupt_that_doesnt_clear_r1_and_jump() {
        let [_, w0, w1] = clear_r1_and_halt();
        let cases = [
            ([RETI, NOP, NOP], "eor r1, r1"),
            ([NOP, w0, w1], "eor r1, r1"),
            ([0x2400, w0, w1], "eor r1, r1"), // eor r0, r0
            ([EOR_R1_R1, RETI, NOP], "doesn't `jmp`"),
            ([EOR_R1_R1, 0x940E, w1], "doesn't `jmp`"), // call, not jmp
            (clear_r1_and_jump(RESET), "hw::halt is at"),
            (clear_r1_and_jump(0x10), "hw::halt is at"),
            (clear_r1_and_jump(0x1000), "hw::halt is at"),
        ];
        for (unhandled, expected) in cases {
            let img = image_with(standard, unhandled);
            let err = vectors(&img, RESET, UNHANDLED, HALT_AT).unwrap_err();
            assert!(err.contains(expected), "{unhandled:04x?}: {err}");
        }
    }

    fn ram_at(data: u32, data_len: u32, bss_len: u32, data_load: u32) -> Ram {
        Ram {
            data_start: data,
            data_end: data + data_len,
            bss_start: data + data_len,
            bss_end: data + data_len + bss_len,
            data_load,
        }
    }

    fn segment(vaddr: u32, paddr: u32, len: usize) -> Segment {
        Segment {
            vaddr,
            paddr,
            data: vec![0; len],
        }
    }

    #[test]
    fn rejects_a_segment_loaded_into_data_space() {
        assert_eq!(all_in_flash(&[]), Ok(()));
        let err = all_in_flash(&[DATA_SPACE + MAPPED_FLASH + 0x2000]).unwrap_err();
        assert!(err.contains("0x80a000"), "{err}");
    }

    #[test]
    fn rejects_segments_that_overlap_in_flash_in_either_order() {
        let text = || segment(0, 0, 0x100);
        for touching in [0x100, 0x200] {
            let segs = [segment(0x80_8000 + touching, touching, 4), text()];
            assert_eq!(apart(&segs), Ok(()), "{touching:#x}");
        }
        for inside in [0, 0x80, 0xFF] {
            let segs = [segment(0x80_8000 + inside, inside, 4), text()];
            let err = apart(&segs).unwrap_err();
            assert!(err.contains("overlap"), "{inside:#x}: {err}");
        }
    }

    #[test]
    fn accepts_empty_data_and_bss() {
        assert_eq!(ram(&ram_at(RAM.start, 0, 0, 0x8252), &[]), Ok(()));
    }

    #[test]
    fn accepts_data_loaded_where_data_load_says() {
        let segs = [segment(RAM.start, 0x252, 4)];
        assert_eq!(ram(&ram_at(RAM.start, 4, 8, 0x8252), &segs), Ok(()));
    }

    #[test]
    fn rejects_data_load_off_by_some_bytes() {
        let segs = [segment(RAM.start, 0x250, 4)];
        assert!(ram(&ram_at(RAM.start, 4, 8, 0x8252), &segs).is_err());
    }

    #[test]
    fn rejects_data_load_outside_the_mapped_window() {
        let segs = [segment(RAM.start, 0x252, 4)];
        let err = ram(&ram_at(RAM.start, 4, 0, 0x0252), &segs).unwrap_err();
        assert!(err.contains("mapped-flash"), "{err}");
    }

    const WINDOW: std::ops::Range<u32> = 0x8000..0x1_0000;

    #[test]
    fn accepts_data_loaded_at_either_end_of_the_mapped_window() {
        assert_eq!(MAPPED_FLASH..MAPPED_FLASH + FLASH_SIZE, WINDOW);
        for paddr in [0, 0x7FFC] {
            let segs = [segment(RAM.start, paddr, 4)];
            let r = ram_at(RAM.start, 4, 8, WINDOW.start + paddr);
            assert_eq!(ram(&r, &segs), Ok(()), "flash {paddr:#06x}");
        }
        let segs = [segment(RAM.start, 0x7FFF, 1)];
        assert_eq!(ram(&ram_at(RAM.start, 1, 0, WINDOW.end - 1), &segs), Ok(()));
    }

    #[test]
    fn rejects_data_that_starts_or_ends_outside_the_mapped_window() {
        for (load, len) in [
            (WINDOW.start - 1, 4),
            (WINDOW.end - 3, 4),
            (WINDOW.end, 4),
            (WINDOW.end, 1),
            (0x1_8000, 4),
        ] {
            let segs = [segment(
                RAM.start,
                load.wrapping_sub(WINDOW.start),
                len as usize,
            )];
            let err = ram(&ram_at(RAM.start, len, 0, load), &segs).unwrap_err();
            assert!(err.contains("mapped-flash"), "{load:#06x}, {len}: {err}");
        }
    }

    #[test]
    fn rejects_sections_out_of_order_or_outside_sram() {
        let mut r = ram_at(RAM.start, 0, 4, 0x8252);
        r.bss_end = r.bss_start - 1;
        assert!(ram(&r, &[]).unwrap_err().contains("__bss_start"));
        assert!(ram(&ram_at(RAM.end - 2, 0, 4, 0x8252), &[]).is_err());
        assert!(ram(&ram_at(RAM.start - 2, 0, 0, 0x8252), &[]).is_err());
    }

    #[test]
    fn checks_rodata_is_linked_at_its_flash_address_in_the_window() {
        let good = [segment(0, 0, 4), segment(0x80_8100, 0x100, 2)];
        assert_eq!(mapped(&good), Ok(()));
        let bad = [segment(0x80_8000, 0x100, 2)];
        assert!(mapped(&bad).is_err());
        let text_moved = [segment(0x10, 0, 4)];
        assert!(mapped(&text_moved).is_err());
        let data = [segment(0x80_7000, 0x200, 2)];
        assert_eq!(mapped(&data), Ok(()), ".data is `ram`'s job");
    }

    #[test]
    fn data_space_starts_where_program_space_stops() {
        let last = DATA_SPACE - 1;
        assert_eq!(mapped(&[segment(last, last, 1)]), Ok(()));
        assert!(mapped(&[segment(last, 0x200, 1)]).is_err());
        assert_eq!(mapped(&[segment(DATA_SPACE, 0x200, 2)]), Ok(()));
        let start = DATA_SPACE + MAPPED_FLASH;
        let end = start + FLASH_SIZE;
        assert!(mapped(&[segment(start, 0x200, 2)]).is_err());
        assert!(mapped(&[segment(end - 1, 0x200, 1)]).is_err());
        assert_eq!(mapped(&[segment(end, 0x200, 2)]), Ok(()));
        assert_eq!(mapped(&[segment(start - 1, 0x200, 2)]), Ok(()));
    }

    #[test]
    fn decodes_out_and_st_z() {
        assert_eq!(out_address(OUT_CCP_R24), Some(CPU_CCP));
        assert_eq!(out_address(0xBE1F), Some(0x3F), "out SREG, r1");
        assert_eq!(out_address(ST_Z_R25), None);
        assert!(is_st_z(ST_Z_R25));
        assert!(!is_st_z(0x8391), "std Z+1, not st Z");
    }

    #[test]
    fn accepts_an_unlock_followed_by_the_write() {
        let text = bytes([NOP, OUT_CCP_R24, ST_Z_R25, NOP, OUT_CCP_R24, ST_Z_R25]);
        assert_eq!(protected_writes(&text), Ok(2));
    }

    #[test]
    fn rejects_an_unlock_with_anything_in_between() {
        let text = bytes([OUT_CCP_R24, NOP, ST_Z_R25]);
        assert!(protected_writes(&text).unwrap_err().contains("0x0000"));
        let text = bytes([NOP, OUT_CCP_R24]);
        assert!(protected_writes(&text).is_err(), "unlock at the very end");
    }

    #[test]
    fn skips_the_address_word_of_two_word_instructions() {
        // 0x9180 is `lds r24, k` and 0x940E is `call k`.
        let text = bytes([0x9180, OUT_CCP_R24, NOP, OUT_CCP_R24, ST_Z_R25]);
        assert_eq!(protected_writes(&text), Ok(1));
        let text = bytes([0x940E, OUT_CCP_R24, OUT_CCP_R24, ST_Z_R25]);
        assert_eq!(protected_writes(&text), Ok(1));
    }

    #[test]
    fn insists_on_at_least_one_protected_write() {
        assert!(protected_writes(&bytes([NOP, ST_Z_R25])).is_err());
    }

    #[test]
    fn accepts_a_sleep_straight_after_sei_or_in_a_loop_of_its_own() {
        let text = bytes([SEI, SLEEP, NOP, SLEEP, RJMP_TO_THE_SLEEP_BEFORE]);
        assert_eq!(sleeps(&text), Ok(2));
    }

    #[test]
    fn rejects_a_sleep_with_anything_between_it_and_sei() {
        let err = sleeps(&bytes([SEI, NOP, SLEEP])).unwrap_err();
        assert!(err.contains("0x0004"), "{err}");
        assert!(sleeps(&bytes([SLEEP, NOP])).is_err());
        assert!(sleeps(&bytes([SEI, NOP])).is_err(), "no sleep at all");
    }

    #[test]
    fn a_sleep_in_the_address_word_of_an_instruction_is_not_one() {
        let text = bytes([0x9180, SLEEP, SEI, SLEEP]);
        assert_eq!(sleeps(&text), Ok(1));
    }

    #[test]
    fn accepts_symbols_with_no_panic_machinery() {
        let symbols = [
            "__reset",
            "__unhandled_interrupt",
            "main",
            "_ZN3kr1k6torch5Torch4tick17h0123456789abcdefE",
            "__halt",
        ];
        assert_eq!(no_panics(symbols), Ok(()));
    }

    #[test]
    fn rejects_a_panic_handler_or_a_bounds_check() {
        let panicking = [
            "main",
            "_ZN4core9panicking18panic_bounds_check17h0123456789abcdefE",
        ];
        let err = no_panics(panicking).unwrap_err();
        assert!(err.contains("panic_bounds_check"), "{err}");
        assert!(err.contains("llvm-objdump"), "{err}");
        assert!(err.contains("avr-codegen"), "{err}");

        let handler = ["rust_begin_unwind", "main"];
        assert!(
            no_panics(handler)
                .unwrap_err()
                .contains("rust_begin_unwind")
        );

        let both = [
            "_ZN4core9panicking5panic17h0123456789abcdefE",
            "rust_begin_unwind",
        ];
        let err = no_panics(both).unwrap_err();
        assert!(
            err.contains("5panic") && err.contains("rust_begin_unwind"),
            "{err}"
        );
    }
}
