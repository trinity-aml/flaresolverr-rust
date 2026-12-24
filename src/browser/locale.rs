//! From a POSIX locale to a language tag a browser would send.

/// Turns a locale into a language tag fit for `--accept-lang` and
/// `Emulation.setUserAgentOverride`, or `None` when it names no language.
///
/// `$LANG` itself will not do: with `--accept-lang=ru_RU.UTF-8` Chrome sends
/// `Accept-Language: ru_RU.UTF-8,ru_RU.UTF;q=0.9`, which no real browser can
/// produce. A whole header value is reduced to its first tag, because Chrome
/// appends its own fallbacks.
pub fn accept_language(locale: &str) -> Option<String> {
    let tag = locale.split([',', ';']).next()?.trim();
    // `.UTF-8` and `@euro` are locale syntax.
    let tag = tag.split(['.', '@']).next()?.replace('_', "-");
    if matches!(tag.to_uppercase().as_str(), "" | "C" | "POSIX") {
        return None;
    }
    let mut parts: Vec<String> = tag.split('-').map(str::to_string).collect();
    let (language, rest) = parts.split_first_mut()?;
    let is_language =
        (2..=3).contains(&language.len()) && language.chars().all(|c| c.is_ascii_alphabetic());
    let are_subtags = rest.iter().all(|part| {
        (2..=8).contains(&part.len()) && part.chars().all(|c| c.is_ascii_alphanumeric())
    });
    if !is_language || !are_subtags {
        return None;
    }
    language.make_ascii_lowercase();
    if let Some(region) = rest.first_mut().filter(|part| part.len() == 2) {
        region.make_ascii_uppercase();
    }
    Some(parts.join("-"))
}

/// [`accept_language`] of `$LANG`.
pub fn from_env() -> Option<String> {
    accept_language(&std::env::var("LANG").ok()?)
}

#[cfg(test)]
mod tests {
    use super::accept_language;

    #[test]
    fn locales() {
        for (locale, want) in [
            ("ru_RU.UTF-8", Some("ru-RU")),
            ("en_US.UTF-8", Some("en-US")),
            ("de_DE@euro", Some("de-DE")),
            ("ru-RU", Some("ru-RU")),
            ("EN_us", Some("en-US")),
            ("ru", Some("ru")),
            ("ru-RU,ru;q=0.9", Some("ru-RU")),
            ("zh_Hans_CN.UTF-8", Some("zh-Hans-CN")),
            (" uk_UA.UTF-8 ", Some("uk-UA")),
            ("C", None),
            ("C.UTF-8", None),
            ("POSIX", None),
            ("", None),
            ("???", None),
            ("english_UNITED_STATES", None),
            ("e", None),
        ] {
            assert_eq!(accept_language(locale).as_deref(), want, "{locale}");
        }
    }
}
