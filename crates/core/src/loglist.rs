//! A list as one log field.

use std::fmt;

/// A list for a log field: its items by `Display`, comma-separated
/// (`general,tech`), the same in text and JSON. `tracing` has no stable way
/// to record an array, and `Debug` would give Rust's own notation
/// (`["general", "tech"]`), quotes and all. Items mustn't hold commas.
#[derive(Debug)]
pub struct LogList<'a, T>(pub &'a [T]);

impl<T: fmt::Display> fmt::Display for LogList<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, item) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            write!(f, "{item}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_are_comma_separated() {
        assert_eq!(LogList(&["general", "tech"]).to_string(), "general,tech");
        assert_eq!(LogList(&[3, 5, 8]).to_string(), "3,5,8");
        assert_eq!(LogList::<u8>(&[]).to_string(), "");
    }
}
