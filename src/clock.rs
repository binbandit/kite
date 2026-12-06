//! Local wall-clock time; handles explicit TZif `TZ` paths and Windows time zone settings.

use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use std::{ffi::OsStr, path::Path};

pub(crate) fn now() -> ZonedDateTime {
    local(Timestamp::now())
}

pub(crate) fn local(time: Timestamp) -> ZonedDateTime {
    let z = match std::env::var_os("TZ") {
        Some(tz) => tzif_file(&tz),
        None => windows_offset(time).map(TimeZone::fixed),
    };
    time.to_zoned_datetime(z.unwrap_or_else(TimeZone::system))
}

fn tzif_file(tz: &OsStr) -> Option<TimeZone> {
    let p = tz.to_str()?;
    let p = p.strip_prefix(':').unwrap_or(p);
    let data = Path::new(p)
        .is_absolute()
        .then(|| std::fs::read(p).ok())??;
    TimeZone::tzif(p, &data).ok()
}

#[cfg(windows)]
fn windows_offset(time: Timestamp) -> Option<jiff::tz::Offset> {
    use windows_sys::Win32::System::Time::{
        DYNAMIC_TIME_ZONE_INFORMATION, GetDynamicTimeZoneInformation, TIME_ZONE_ID_INVALID,
    };
    let mut z = DYNAMIC_TIME_ZONE_INFORMATION::default();
    if unsafe { GetDynamicTimeZoneInformation(&mut z) } == TIME_ZONE_ID_INVALID {
        return None;
    }
    windows_offset_in(&z, time)
}

#[cfg(windows)]
fn windows_offset_in(
    zone: &windows_sys::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION,
    time: Timestamp,
) -> Option<jiff::tz::Offset> {
    use windows_sys::Win32::{
        Foundation::SYSTEMTIME, System::Time::SystemTimeToTzSpecificLocalTimeEx,
    };
    let u = Timestamp::from_second(time.as_second())
        .ok()?
        .to_zoned_datetime(TimeZone::UTC)
        .datetime();
    let univ = SYSTEMTIME {
        wYear: u.year().try_into().ok()?,
        wMonth: u.month().try_into().ok()?,
        wDay: u.day().try_into().ok()?,
        wHour: u.hour().try_into().ok()?,
        wMinute: u.minute().try_into().ok()?,
        wSecond: u.second().try_into().ok()?,
        ..Default::default()
    };
    let mut loc = SYSTEMTIME::default();
    if unsafe { SystemTimeToTzSpecificLocalTimeEx(zone, &univ, &mut loc) } == 0 {
        return None;
    }
    let dt = jiff::civil::DateTime::new(
        loc.wYear.try_into().ok()?,
        loc.wMonth.try_into().ok()?,
        loc.wDay.try_into().ok()?,
        loc.wHour.try_into().ok()?,
        loc.wMinute.try_into().ok()?,
        loc.wSecond.try_into().ok()?,
        0,
    )
    .ok()?;
    jiff::tz::Offset::from_seconds(dt.duration_since(u).as_secs().try_into().ok()?).ok()
}

#[cfg(not(windows))]
fn windows_offset(_: Timestamp) -> Option<jiff::tz::Offset> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    const SUMMER: i64 = 1_785_672_000;

    #[test]
    fn tzif_file_handles_explicit_paths_and_fallthrough() {
        let mut d = b"TZif".to_vec();
        d.extend([0; 16]);
        for n in [0u32, 0, 0, 0, 1, 4] {
            d.extend(n.to_be_bytes());
        }
        d.extend((-8 * 3600i32).to_be_bytes());
        d.extend(b"\0\0-08\0");
        let r = TempDir::new("kite-clock-tzif");
        std::fs::create_dir_all(r.join("zoneinfo")).unwrap();
        let f = r.join("zoneinfo/UTC");
        std::fs::write(&f, d).unwrap();
        let p = f.to_str().unwrap();
        for tz in [format!(":{p}"), p.into()] {
            let z = tzif_file(OsStr::new(&tz)).unwrap();
            let dt = Timestamp::from_second(SUMMER).unwrap().to_zoned_datetime(z);
            let s = dt.strftime("%b %-d %H:%M %:z").to_string();
            assert_eq!(s, "Aug 2 04:00 -08:00");
        }
        let m = TempDir::new("kite-clock-missing").join("zoneinfo/UTC");
        let ms = m.to_str().unwrap();
        for tz in [
            "America/Los_Angeles",
            ":America/Los_Angeles",
            "PST8PDT,M3.2.0,M11.1.0",
            "../zoneinfo/UTC",
            ms,
        ] {
            assert!(tzif_file(OsStr::new(tz)).is_none(), "{tz}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_offsets_keep_instant_and_follow_custom_zones() {
        use windows_sys::Win32::{
            Foundation::SYSTEMTIME, System::Time::DYNAMIC_TIME_ZONE_INFORMATION,
        };
        const WINTER: i64 = 1_767_355_200;
        for s in [SUMMER, WINTER] {
            let t = Timestamp::from_second(s).unwrap();
            assert!(windows_offset(t).unwrap().seconds().abs() <= 14 * 3600);
            assert_eq!(local(t).timestamp(), t);
        }
        let off = |z: &DYNAMIC_TIME_ZONE_INFORMATION, s| {
            windows_offset_in(z, Timestamp::from_second(s).unwrap())
                .unwrap()
                .seconds()
                / 3600
        };
        let date = |y, m, d| SYSTEMTIME {
            wYear: y,
            wMonth: m,
            wDay: d,
            wHour: 2,
            ..Default::default()
        };
        let mut z = DYNAMIC_TIME_ZONE_INFORMATION {
            Bias: 480,
            DaylightBias: -60,
            DynamicDaylightTimeDisabled: true,
            ..Default::default()
        };
        assert_eq!((off(&z, SUMMER), off(&z, WINTER)), (-8, -8));
        (z.DaylightDate, z.StandardDate) = (date(2026, 3, 8), date(2026, 11, 1));
        assert_eq!((off(&z, SUMMER), off(&z, WINTER)), (-7, -8));
    }
}
