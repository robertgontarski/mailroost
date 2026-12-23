//! Dates as the JSON output writes them.

/// Date and time of day in UTC; `None` outside the years 0000 to 9999.
fn civil(seconds: i64) -> Option<(i64, i64, i64, i64, i64, i64)> {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    // why: days counted from 0000-03-01, so that the leap day ends a year
    let days = days.checked_add(719_468)?;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = era
        .checked_mul(400)?
        .checked_add(year_of_era + i64::from(month <= 2))?;
    (0..=9999)
        .contains(&year)
        .then_some((year, month, day, rest / 3600, rest / 60 % 60, rest % 60))
}

/// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ`; `None` without a date or outside the years 0000 to 9999.
pub fn json_date(seconds: Option<i64>) -> Option<String> {
    let (year, month, day, hour, minute, second) = civil(seconds?)?;
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}
