//! The R2 throttle notch in vehicles, ported from the title's PS5 build
//! (VIctory-xmem `vehicle_notch`, PR #367).
//!
//! Both builds keep a per-frame vehicle trigger producer (Xbox `0x140d1b510`)
//! that drives the trigger-effect sources by name. On the PS5 (`sub_5B32C20`,
//! 0x5b34543..0x5b35a0e) the source 1937662562 gives R2 the "notch" profile
//! the chooser picks for cars: one bump at 70% of the pull. The Xbox build has
//! the same source and data but its producer only turns the source off. This
//! wraps the producer's call and, after it, does what the PS5 does:
//!
//! - only for vehicle classes other than 8 (class 8 is left as the title
//!   leaves it), with the producer's gate (`0x140d1bab0`) and the vehicle's
//!   component-12 byte +0x14d (a script-set flag; no component counts as set).
//!   The PS5 also asks a user setting (+0x27c of its settings object), which
//!   the Xbox build has no counterpart of; a DualSense being the pad slot 0
//!   is read from ([`sony_pad::live_dualsense`]) stands for it, so other
//!   pads see the title's own behaviour;
//! - classes 9 to 11 take the profile as it is;
//! - otherwise the profile holds while the vehicle's component 17 has both
//!   words at +0x5d0/+0x5d8 set, recording the throttle each frame; without
//!   them it holds only while the throttle stays within 0.1 of the recorded
//!   value, and is dropped (the record reset to -1) once it moves further.
//!
//! The PS5 reads the throttle as the control value of the vehicle's
//! accelerate action; here it is the DualSense's own right trigger as its
//! last report gave it, the trigger the notch is shown on. (VIctory-xmem
//! reads the title's pad object for it, at +0x4c; nothing of the title's is
//! kept here between calls.) While no DualSense is live the block does not
//! run and the recorded throttle is forgotten, so a pad that comes back
//! starts as the PS5 does.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::sony_pad;

/// The producer's call in its caller `0x140d1ab40`, the producer, and the
/// call's bytes (`E8` and the distance from its end to the producer).
const CALL_SITE: usize = 0xd1_ab6a;
const PRODUCER: usize = 0xd1_b510;
const CALL: [u8; 5] = {
    let rel = ((PRODUCER - (CALL_SITE + 5)) as u32).to_le_bytes();
    [0xe8, rel[0], rel[1], rel[2], rel[3]]
};
/// The title functions the PS5 block calls, as the Xbox build has them.
const PLAYER_VEHICLE: usize = 0x4dd_7540;
const CONTROL_MODE: usize = 0x74_f3b0;
const PROFILE_CHOOSER: usize = 0xd1_bc90;
const PRODUCER_GATE: usize = 0xd1_bab0;
const SOURCE_FIND: usize = 0xd1_b0b0;
const SOURCE_GET: usize = 0xd1_b010;
const COMPONENT_12: usize = 0x4ec_2d10;
const COMPONENT_17: usize = 0x4e2_4670;

/// The notch source's name, and the type its object answers to.
const NOTCH_SOURCE: u32 = 1_937_662_562;
const SOURCE_TYPE: u32 = 3_185_043_843;

/// The producer leaves nothing in `rax` that its one caller reads.
type Producer = extern "system" fn(usize, usize);
type Lookup = extern "system" fn(u32) -> usize;
type Mode = extern "system" fn(usize) -> u32;
type Chooser = extern "system" fn(usize, *mut u32, *mut u32, u8) -> u64;
type Gate = extern "system" fn(u32, u64, u8) -> u8;
type Find = extern "system" fn(usize, *mut [u8; 4], u32) -> u64;
type Get = extern "system" fn(usize, *mut [usize; 2], *const [u8; 4]) -> u64;
type IsType = extern "system" fn(usize, u32) -> u8;
type SetKey = extern "system" fn(usize, u32);

static BASE: AtomicUsize = AtomicUsize::new(0);
static LOG: AtomicBool = AtomicBool::new(false);
/// The PS5's recorded throttle (its global 0xA97B390), as f32 bits; -1 at start.
static RECORDED: AtomicU32 = AtomicU32::new(NO_RECORD);
const NO_RECORD: u32 = (-1.0f32).to_bits();
/// The last decision logged, to log changes only.
static LAST: AtomicU64 = AtomicU64::new(u64::MAX);

/// What the PS5 block decides for one frame: whether the notch profile is
/// applied. `recorded` is its stored throttle.
fn decide(class: u8, gated: bool, geared: bool, throttle: f32, recorded: &mut f32) -> bool {
    if !gated {
        return false;
    }
    if (9..=11).contains(&class) {
        return true;
    }
    if geared {
        *recorded = throttle;
        return true;
    }
    // As compared there: off unless recorded+0.1 > throttle > recorded-0.1.
    if *recorded + 0.1 > throttle && throttle > *recorded - 0.1 {
        return true;
    }
    *recorded = -1.0;
    false
}

/// The title function at `offset`.
///
/// # Safety
/// `T` is the function pointer type of the title function at `offset` (see
/// the constants above), and [`install`] has stored the image's base.
unsafe fn at<T: Copy>(offset: usize) -> T {
    const { assert!(size_of::<T>() == size_of::<usize>()) };
    let addr = BASE.load(Ordering::Relaxed) + offset;
    // SAFETY: a function pointer of the address's size, by contract.
    unsafe { std::mem::transmute_copy(&addr) }
}

extern "system" fn producer(owner: usize, player: usize) {
    // SAFETY: the title's producer, called where the title calls it, with
    // its arguments; the block after it reads what the producer has read.
    unsafe {
        at::<Producer>(PRODUCER)(owner, player);
        match sony_pad::live_dualsense() {
            Some(pad) => notch(owner, player, pad.right_trigger.clamp(0.0, 1.0)),
            None => RECORDED.store(NO_RECORD, Ordering::Relaxed),
        }
    }
}

/// The PS5 block for source 1937662562, run after the Xbox producer, with
/// the pad's right trigger (0 to 1) as the `throttle`.
///
/// # Safety
/// `owner` and `player` are what the title passes its vehicle producer.
unsafe fn notch(owner: usize, player: usize, throttle: f32) {
    if owner == 0 || player == 0 {
        return;
    }
    // SAFETY (whole block): the reads follow the producer's own; the calls
    // are the title functions it and the PS5 block call, on the title's
    // thread, with the arguments they are given there.
    unsafe {
        let player_id = *((player + 156) as *const u32);
        let holder = at::<Lookup>(PLAYER_VEHICLE)(player_id);
        if holder == 0 || *((holder + 16) as *const u8) & 0x20 == 0 {
            return;
        }
        let vehicle = *((holder + 2200) as *const usize);
        if vehicle == 0 {
            return;
        }
        let class = *((vehicle + 250) as *const u8);
        if class == 8 {
            return;
        }
        let vehicle_id = *((vehicle + 156) as *const u32);
        let mode = at::<Mode>(CONTROL_MODE)(player);
        let simple = (mode & !2) == 0 || mode == 3;
        let (mut key, mut other) = (0u32, 0u32);
        at::<Chooser>(PROFILE_CHOOSER)(vehicle, &mut key, &mut other, simple as u8);
        let gate = at::<Gate>(PRODUCER_GATE)(player_id, vehicle_id as u64, class) != 0;
        let flagged = match at::<Lookup>(COMPONENT_12)(vehicle_id) {
            0 => true,
            c => *((c + 0x14d) as *const u8) != 0,
        };
        let geared = match at::<Lookup>(COMPONENT_17)(vehicle_id) {
            0 => false,
            c => *((c + 0x5d0) as *const u16) != 0xffff && *((c + 0x5d8) as *const u16) != 0xffff,
        };
        let mut recorded = f32::from_bits(RECORDED.load(Ordering::Relaxed));
        let apply = decide(class, gate && flagged, geared, throttle, &mut recorded);
        RECORDED.store(recorded.to_bits(), Ordering::Relaxed);

        let registry = owner + 704;
        let mut handle = [0u8; 4];
        at::<Find>(SOURCE_FIND)(registry, &mut handle, NOTCH_SOURCE);
        if handle[2] == 0 || u16::from_le_bytes([handle[0], handle[1]]) == 0 {
            return;
        }
        let key_handle = [handle[0], handle[1], handle[2], 0];
        let mut got = [0usize; 2];
        at::<Get>(SOURCE_GET)(registry, &mut got, &key_handle);
        let (refs, source) = (got[0], got[1]);
        if source == 0 {
            return;
        }
        let table = *(source as *const *const usize);
        let is_type: IsType = std::mem::transmute(*table);
        let busy = &*((owner + 744) as *const AtomicI32);
        if is_type(source, SOURCE_TYPE) != 0 {
            busy.fetch_add(1, Ordering::SeqCst);
            (*(refs as *const AtomicI32)).fetch_sub(1, Ordering::SeqCst);
            if apply {
                let set_key: SetKey = std::mem::transmute(*table.add(10));
                set_key(source, key);
            } else {
                *((source + 24) as *mut u8) = 0;
            }
            busy.fetch_sub(1, Ordering::SeqCst);
        } else {
            (*(refs as *const AtomicI32)).fetch_sub(1, Ordering::SeqCst);
        }

        if LOG.load(Ordering::Relaxed) {
            let state = (class as u64)
                | (gate as u64) << 8
                | (flagged as u64) << 9
                | (geared as u64) << 10
                | (apply as u64) << 11
                | (key as u64) << 12;
            if LAST.swap(state, Ordering::Relaxed) != state {
                tracing::info!(
                    class,
                    gate,
                    flagged,
                    geared,
                    throttle,
                    recorded,
                    apply,
                    key = format_args!("{key:#010x}"),
                    "R2 notch (PS5 vehicle block)"
                );
            }
        }
    }
}

/// Wraps the vehicle producer's call so the PS5 notch block runs after it.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs yet.
pub(crate) unsafe fn install(base: usize, size: usize, log: bool) {
    if CALL_SITE + 5 > size {
        return;
    }
    BASE.store(base, Ordering::Relaxed);
    LOG.store(log, Ordering::Relaxed);
    let hook = producer as extern "system" fn(usize, usize) as usize;
    // SAFETY: a call inside the mapped image (checked above), compared with
    // `CALL` before it is written; `producer` has the producer's signature,
    // and nothing runs yet.
    match unsafe { crate::detour::call_site(base + CALL_SITE, &CALL, hook) } {
        Ok(()) => tracing::info!(
            "R2 notch: the PS5 vehicle block runs after the title's vehicle trigger producer (DualSense only)"
        ),
        Err(crate::detour::DetourError::OtherCode(_)) => {
            tracing::warn!("R2 notch: not installed, the call is not the expected one (another build?)")
        }
        Err(e) => tracing::warn!(error = %e, "R2 notch: not installed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_bytes() {
        assert_eq!(CALL, [0xe8, 0xa1, 0x09, 0x00, 0x00]);
    }

    #[test]
    fn decisions() {
        let mut r = -1.0;
        // Gate off: nothing applied, record kept.
        assert!(!decide(0, false, true, 0.5, &mut r));
        assert_eq!(r, -1.0);
        // Classes 9..11 take the profile as it is.
        assert!(decide(10, true, false, 0.9, &mut r));
        assert_eq!(r, -1.0);
        // Geared: applied, throttle recorded.
        assert!(decide(0, true, true, 0.4, &mut r));
        assert_eq!(r, 0.4);
        // Not geared: holds within 0.1 of the record...
        assert!(decide(0, true, false, 0.45, &mut r));
        assert!(decide(0, true, false, 0.35, &mut r));
        // ...and drops (record reset) once further.
        assert!(!decide(0, true, false, 0.55, &mut r));
        assert_eq!(r, -1.0);
        assert!(!decide(0, true, false, 0.0, &mut r));
        // At rest with a reset record: -1 is within reach only of -1.
        assert!(decide(0, true, false, -1.0, &mut r));
    }
}
