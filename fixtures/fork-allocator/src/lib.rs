//! Sites that a test runs in the child of a `fork`, before its `exec`, where the
//! allocator of the test binary must not be used. Each kind of table the runtime keeps
//! per thread has a site before 80 statement sites and one after them, so that the later
//! site is on a page of the tables that a thread recording only the earlier one has not.

use std::cell::Cell;

/// Runs a statement site on a thread of its own, so that the runtime has read its
/// settings before a test forks.
pub fn warm(level: u8) -> u8 {
    let seen = Cell::new(0u8);
    seen.set(level);
    seen.get()
}

pub fn compare_low(level: u8) -> bool {
    level > 3
}

pub fn bits_low(seen: &Cell<u8>) {
    seen.set(1);
}

pub fn cast_low(level: u8) -> u32 {
    (level as u32) ^ 1
}

/// Never run: it only puts the sites below far from those above.
pub fn filler(seen: &Cell<u8>) {
    seen.set(0);
    seen.set(1);
    seen.set(2);
    seen.set(3);
    seen.set(4);
    seen.set(5);
    seen.set(6);
    seen.set(7);
    seen.set(8);
    seen.set(9);
    seen.set(10);
    seen.set(11);
    seen.set(12);
    seen.set(13);
    seen.set(14);
    seen.set(15);
    seen.set(16);
    seen.set(17);
    seen.set(18);
    seen.set(19);
    seen.set(20);
    seen.set(21);
    seen.set(22);
    seen.set(23);
    seen.set(24);
    seen.set(25);
    seen.set(26);
    seen.set(27);
    seen.set(28);
    seen.set(29);
    seen.set(30);
    seen.set(31);
    seen.set(32);
    seen.set(33);
    seen.set(34);
    seen.set(35);
    seen.set(36);
    seen.set(37);
    seen.set(38);
    seen.set(39);
    seen.set(40);
    seen.set(41);
    seen.set(42);
    seen.set(43);
    seen.set(44);
    seen.set(45);
    seen.set(46);
    seen.set(47);
    seen.set(48);
    seen.set(49);
    seen.set(50);
    seen.set(51);
    seen.set(52);
    seen.set(53);
    seen.set(54);
    seen.set(55);
    seen.set(56);
    seen.set(57);
    seen.set(58);
    seen.set(59);
    seen.set(60);
    seen.set(61);
    seen.set(62);
    seen.set(63);
    seen.set(64);
    seen.set(65);
    seen.set(66);
    seen.set(67);
    seen.set(68);
    seen.set(69);
    seen.set(70);
    seen.set(71);
    seen.set(72);
    seen.set(73);
    seen.set(74);
    seen.set(75);
    seen.set(76);
    seen.set(77);
    seen.set(78);
    seen.set(79);
}

pub fn compare_high(level: u8) -> bool {
    level > 3
}

pub fn bits_high(seen: &Cell<u8>) {
    seen.set(1);
}

pub fn cast_high(level: u8) -> u32 {
    (level as u32) ^ 1
}
