//! Port of `src/standup/render.py` — stub, not yet ported, apart from
//! [`humanize`], which the Attributed Diff (`diffview`) imports. The render
//! port keeps it as is.

use chrono::{DateTime, Local, Utc};

/// A timestamp as the views print it, in the local timezone: `HH:MM` today,
/// `yesterday HH:MM`, a weekday within the week, else `Mon DD`. Empty for
/// `None`. (`chrono`'s `%a`/`%b` are English, as Python's under the C locale.)
pub fn humanize(dt: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(dt) = dt else {
        return String::new();
    };
    let local = dt.with_timezone(&Local);
    let nloc = now.with_timezone(&Local);
    let days = (nloc.date_naive() - local.date_naive()).num_days();
    if days <= 0 {
        return local.format("%H:%M").to_string();
    }
    if days == 1 {
        return format!("yesterday {}", local.format("%H:%M"));
    }
    if days < 7 {
        return local.format("%a %H:%M").to_string();
    }
    local.format("%b %d").to_string()
}
