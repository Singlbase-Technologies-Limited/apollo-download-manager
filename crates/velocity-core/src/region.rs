//! The computer's region, as a two-letter country code (#564): read from the system, with no
//! network call, so mirrors in the user's own country can come first (PO decision "Windows
//! region").

/// The country the computer's region names, upper case; `None` when it names none, or a region
/// that isn't a country.
pub fn home_country() -> Option<String> {
    system_region()
}

/// Windows: the region the user chose in Settings, "Country or region".
#[cfg(windows)]
fn system_region() -> Option<String> {
    use windows_sys::Win32::Globalization::GetUserDefaultGeoName;
    let mut name = [0u16; 16];
    // SAFETY: `name` is a writable buffer of `name.len()` UTF-16 units that outlives the call,
    // which writes at most that many, its terminating NUL included.
    let written = unsafe { GetUserDefaultGeoName(name.as_mut_ptr(), name.len() as i32) };
    let written = usize::try_from(written).ok().filter(|&n| n > 0)?;
    // The count includes the terminating NUL.
    let name = String::from_utf16(&name[..written - 1]).ok()?;
    country(&name)
}

/// Linux and the rest: the locale's territory, as in `de_DE.UTF-8`.
#[cfg(not(windows))]
fn system_region() -> Option<String> {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty())
        .and_then(|locale| territory(&locale))
}

/// The territory of a POSIX locale `language_TERRITORY.codeset@modifier`.
#[cfg_attr(
    windows,
    allow(dead_code, reason = "Windows reads its region, not a locale")
)]
fn territory(locale: &str) -> Option<String> {
    let name = locale.split(['.', '@']).next()?;
    country(name.split_once('_')?.1)
}

/// `name` as a country code: two ASCII letters. A numeric region such as `419` (Latin America)
/// is no country.
fn country(name: &str) -> Option<String> {
    (name.len() == 2 && name.bytes().all(|b| b.is_ascii_alphabetic()))
        .then(|| name.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locale_names_its_territory_as_the_country() {
        assert_eq!(territory("de_DE.UTF-8").as_deref(), Some("DE"));
        assert_eq!(territory("en_au").as_deref(), Some("AU"));
        assert_eq!(territory("sr_RS@latin").as_deref(), Some("RS"));
        assert_eq!(territory("C.UTF-8"), None);
        assert_eq!(territory("POSIX"), None);
        assert_eq!(territory("es_419"), None);
    }

    #[test]
    fn the_systems_region_is_a_country_code_or_none() {
        if let Some(c) = home_country() {
            assert!(
                c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()),
                "{c}"
            );
        }
    }
}
