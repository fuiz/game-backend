//! Player name management and validation
//!
//! This module handles the assignment and validation of player names within
//! a game session. It ensures name uniqueness, filters inappropriate content,
//! and maintains bidirectional mappings between player IDs and names.

mod pets;
mod romans;
mod word_list;

use std::collections::BTreeMap;

use iddqd::{BiHashItem, BiHashMap, bi_upcast};
use rustc_hash::FxBuildHasher;
use rustrict::CensorStr;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;

use super::{game::Profanity, text::tidy, watcher::Id};

/// Defines the style of automatically generated player names
///
/// When random names are enabled, this enum determines what type of
/// names are generated for players who don't choose their own names.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, garde::Validate)]
#[garde(context(crate::settings::Settings))]
pub enum NameStyle {
    /// Roman-style names (praenomen + nomen, optionally + cognomen)
    Roman(#[garde(range(min = 2, max = 3))] usize),
    /// Pet-style names (adjective + animal combinations)
    Petname(#[garde(range(min = 2, max = 3))] usize),
}

impl Default for NameStyle {
    /// Default name style is Petname with 2 words
    fn default() -> Self {
        Self::Petname(2)
    }
}

/// Trait for generating names according to a specific naming scheme.
///
/// Implementors of this trait provide a method to generate and return a name
/// based on their scheme.
pub trait NamingScheme {
    /// Generates and returns a name according to the naming scheme.
    fn get_name(&self, rng: &mut impl crate::tick::Rng) -> String;

    /// Generates and returns the plural form of a name according to the naming scheme.
    ///
    /// # Returns
    ///
    /// A pluralized version of the generated name as a String.
    fn get_plural_name(&self, rng: &mut impl crate::tick::Rng) -> String;
}

impl NamingScheme for NameStyle {
    fn get_name(&self, rng: &mut impl crate::tick::Rng) -> String {
        match self {
            Self::Roman(count) => romans::roman_name(&romans::NameConfig { praenomen: *count > 2 }, rng),
            Self::Petname(count) => pets::pet_name(&pets::NameConfig { parts: *count as u8 }, rng),
        }
        .join(" ")
    }

    fn get_plural_name(&self, rng: &mut impl crate::tick::Rng) -> String {
        match self {
            Self::Roman(count) => romans::roman_name_plural(&romans::NameConfig { praenomen: *count > 2 }, rng),
            Self::Petname(count) => pets::pet_name_plural(&pets::NameConfig { parts: *count as u8 }, rng),
        }
        .join(" ")
    }
}

/// One `(id, name)` entry in [`Names`]. Stored once; the `id` and `name`
/// keys are projected via [`BiHashItem`] so the bimap doesn't duplicate
/// either side.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serializable", derive(Serialize, Deserialize))]
struct NameEntry {
    id: Id,
    name: String,
}

impl BiHashItem for NameEntry {
    type K1<'a> = Id;
    type K2<'a> = &'a str;

    fn key1(&self) -> Self::K1<'_> {
        self.id
    }

    fn key2(&self) -> Self::K2<'_> {
        &self.name
    }

    bi_upcast!();
}

/// Manages player names and their associations with player IDs.
///
/// One [`NameEntry`] per name, indexed both by `id` and by `name` via
/// `iddqd::BiHashMap`. FxHash on the projected keys since `Id` is uniformly
/// random and names are short. When `prefix_index` is `Some`, a secondary
/// `BTreeMap` keyed by the lowercased name powers O(log N + matches)
/// prefix lookups; otherwise `prefix_search` returns no results and
/// `set_name` skips the maintenance cost.
#[derive(Debug, Default, Clone)]
#[cfg_attr(feature = "serializable", derive(Serialize, Deserialize))]
pub struct Names {
    map: BiHashMap<NameEntry, FxBuildHasher>,
    prefix_index: Option<BTreeMap<String, Id>>,
}

/// Errors that can occur during name validation and assignment
#[derive(Error, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The requested name is already in use by another player
    #[error("name already in-use")]
    Used,
    /// The player already has an assigned name
    #[error("player has an existing name")]
    Assigned,
    /// The name is empty or contains only whitespace
    #[error("name cannot be empty")]
    Empty,
    /// The name contains inappropriate content
    #[error("name is inappropriate")]
    Sinful,
    /// The name exceeds the maximum allowed length
    #[error("name is too long")]
    TooLong,
}

/// Key of a name in the prefix index. The lowercased name alone would let
/// "ann" take the place of "Ann", so the name itself follows it.
fn prefix_key(name: &str) -> String {
    format!("{}\0{name}", name.to_lowercase())
}

impl Names {
    /// Constructs a `Names` that maintains a sorted prefix index for
    /// [`Self::prefix_search`]. Use when the game runs preference-mode teams;
    /// otherwise prefer [`Names::default`] to skip the per-insert maintenance
    /// cost (`prefix_search` will return no results in that case).
    pub fn with_prefix_index() -> Self {
        Self {
            map: BiHashMap::default(),
            prefix_index: Some(BTreeMap::new()),
        }
    }

    /// Retrieves the name associated with a player ID
    ///
    /// # Arguments
    ///
    /// * `id` - The player ID to look up
    ///
    /// # Returns
    ///
    /// The player's name if they have one assigned, otherwise `None`
    pub fn get_name(&self, id: &Id) -> Option<&str> {
        self.map.get1(id).map(|entry| entry.name.as_str())
    }

    /// Retrieves the name associated with a player ID, or "Unknown" if not found
    ///
    /// # Arguments
    ///
    /// * `id` - The player ID to look up
    ///
    /// # Returns
    ///
    /// The player's name if they have one assigned, otherwise "Unknown"
    pub fn get_name_or_unknown(&self, id: &Id) -> &str {
        self.get_name(id).unwrap_or("Unknown")
    }

    /// Assigns a name to a player after validation
    ///
    /// This method performs comprehensive validation including length limits,
    /// content filtering, uniqueness checking, and ensures the player doesn't
    /// already have a name assigned.
    ///
    /// # Arguments
    ///
    /// * `id` - The player ID to assign the name to
    /// * `name` - The requested name. Invisible characters and extra spaces are
    ///   taken out, so nobody can take a name that looks like someone else's.
    /// * `profanity` - When [`Profanity::Censor`], reject names that the
    ///   rustrict profanity filter flags as inappropriate; with
    ///   [`Profanity::Allow`] the check is skipped entirely.
    ///
    /// # Returns
    ///
    /// The cleaned and assigned name on success, or an error describing
    /// why the name was rejected.
    ///
    /// # Errors
    ///
    /// * `Error::TooLong` - Name exceeds 30 bytes
    /// * `Error::Empty` - Name is empty after trimming whitespace
    /// * `Error::Sinful` - Name contains inappropriate content
    /// * `Error::Used` - Name is already taken by another player
    /// * `Error::Assigned` - Player already has a name assigned
    pub fn set_name(&mut self, id: Id, name: &str, profanity: Profanity) -> Result<String, Error> {
        let name: String = rustrict::trim_whitespace(&tidy(name)).nfc().collect();
        if name.len() > 30 {
            return Err(Error::TooLong);
        }
        if name.is_empty() {
            return Err(Error::Empty);
        }
        if matches!(profanity, Profanity::Censor) && name.is_inappropriate() {
            return Err(Error::Sinful);
        }
        match self.map.insert_unique(NameEntry { id, name: name.clone() }) {
            Ok(()) => {
                if let Some(index) = &mut self.prefix_index {
                    index.insert(prefix_key(&name), id);
                }
                Ok(name)
            }
            Err(dup) => {
                if dup.duplicates().iter().any(|duplicate| duplicate.id == id) {
                    Err(Error::Assigned)
                } else {
                    Err(Error::Used)
                }
            }
        }
    }

    /// Retrieves the player ID associated with a name
    ///
    /// # Arguments
    ///
    /// * `name` - The name to look up
    ///
    /// # Returns
    ///
    /// The player ID if the name is assigned, otherwise `None`
    pub fn get_id(&self, name: &str) -> Option<Id> {
        self.map.get2(name).map(|e| e.id)
    }

    /// Removes the name associated with `id`, freeing it so another player
    /// can take it. Returns the previous name if one was assigned.
    pub fn remove_name(&mut self, id: &Id) -> Option<String> {
        let entry = self.map.remove1(*id)?;
        if let Some(index) = &mut self.prefix_index {
            index.remove(&prefix_key(&entry.name));
            // Games saved before keys carried the name itself.
            let bare = entry.name.to_ascii_lowercase();
            if index.get(&bare) == Some(id) {
                index.remove(&bare);
            }
        }
        Some(entry.name)
    }

    /// Case-insensitive prefix search backed by a sorted index. Returns
    /// up to `max_results` matches in alphabetical order, with `self_id`
    /// excluded. If any match equals `query` case-insensitively, that match
    /// is returned alone (exact-match disambiguation).
    pub fn prefix_search(&self, query: &str, self_id: Id, max_results: usize) -> Vec<&str> {
        let Some(index) = &self.prefix_index else {
            return Vec::new();
        };
        let query_lower = query.to_lowercase();
        let mut matches: Vec<&str> = Vec::with_capacity(max_results);

        for (lower_name, &id) in index.range(query_lower.clone()..) {
            if !lower_name.starts_with(&query_lower) {
                break;
            }
            if id == self_id {
                continue;
            }
            if let Some(entry) = self.map.get1(&id) {
                matches.push(entry.name.as_str());
                if matches.len() >= max_results {
                    break;
                }
            }
        }

        if let Some(exact) = matches.iter().copied().find(|name| name.to_lowercase() == query_lower) {
            return vec![exact];
        }

        matches
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::tick::testing::TestRng;

    #[test]
    fn test_names_set_and_get() {
        let mut names = Names::default();
        let id = Id::new();

        let result = names.set_name(id, "TestPlayer", Profanity::Censor);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "TestPlayer");

        assert_eq!(names.get_name(&id), Some("TestPlayer"));
        assert_eq!(names.get_id("TestPlayer"), Some(id));
    }

    #[test]
    fn test_names_too_long() {
        let mut names = Names::default();
        let id = Id::new();

        let long_name = "a".repeat(31);
        let result = names.set_name(id, &long_name, Profanity::Censor);
        assert_eq!(result, Err(Error::TooLong));
    }

    #[test]
    fn test_names_max_length_allowed() {
        let mut names = Names::default();
        let id = Id::new();

        let max_name = "a".repeat(30);
        let result = names.set_name(id, &max_name, Profanity::Censor);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), max_name);
    }

    #[test]
    fn test_names_empty_name() {
        let mut names = Names::default();
        let id = Id::new();

        assert_eq!(names.set_name(id, "", Profanity::Censor), Err(Error::Empty));
        assert_eq!(names.set_name(id, "   ", Profanity::Censor), Err(Error::Empty));
        assert_eq!(names.set_name(id, "\t\n", Profanity::Censor), Err(Error::Empty));
    }

    #[test]
    fn test_names_whitespace_trimming() {
        let mut names = Names::default();
        let id = Id::new();

        let result = names.set_name(id, "  TestPlayer  ", Profanity::Censor);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "TestPlayer");

        assert_eq!(names.get_name(&id), Some("TestPlayer"));
    }

    #[test]
    fn test_names_duplicate_error() {
        let mut names = Names::default();
        let id1 = Id::new();
        let id2 = Id::new();
        let id3 = Id::new();

        names.set_name(id1, "Player", Profanity::Censor).unwrap();
        let result = names.set_name(id2, "Player", Profanity::Censor);
        assert_eq!(result, Err(Error::Used));

        // Test that whitespace-trimmed names are also considered duplicates
        let result_with_whitespace = names.set_name(id3, "  Player  ", Profanity::Censor);
        assert_eq!(result_with_whitespace, Err(Error::Used));
    }

    #[test]
    fn test_names_already_assigned_error() {
        let mut names = Names::default();
        let id = Id::new();

        names.set_name(id, "FirstName", Profanity::Censor).unwrap();
        let result = names.set_name(id, "SecondName", Profanity::Censor);
        assert_eq!(result, Err(Error::Assigned));

        // Original name should still be there
        assert_eq!(names.get_name(&id), Some("FirstName"));
    }

    #[test]
    fn test_names_inappropriate_content() {
        let mut names = Names::default();
        let id = Id::new();

        // Test some inappropriate words that rustrict should catch
        let inappropriate_names = ["damn", "fuck", "shit"];

        for name in inappropriate_names {
            let result = names.set_name(id, name, Profanity::Censor);
            assert_eq!(
                result,
                Err(Error::Sinful),
                "Expected '{name}' to be flagged as inappropriate"
            );
        }
    }

    #[test]
    fn test_names_get_nonexistent() {
        let names = Names::default();
        let id = Id::new();

        assert_eq!(names.get_name(&id), None);
        assert_eq!(names.get_id("NonexistentPlayer"), None);
    }

    #[cfg(feature = "serializable")]
    #[test]
    fn test_names_serialization_deserialization() {
        let mut original = Names::default();
        let id1 = Id::new();
        let id2 = Id::new();

        original.set_name(id1, "Player1", Profanity::Censor).unwrap();
        original.set_name(id2, "Player2", Profanity::Censor).unwrap();

        // Serialize
        let serialized = serde_json::to_string(&original).unwrap();

        // Deserialize
        let deserialized: Names = serde_json::from_str(&serialized).unwrap();

        // Check that all data is preserved
        assert_eq!(deserialized.get_name(&id1), Some("Player1"));
        assert_eq!(deserialized.get_name(&id2), Some("Player2"));
        assert_eq!(deserialized.get_id("Player1"), Some(id1));
        assert_eq!(deserialized.get_id("Player2"), Some(id2));
    }

    #[cfg(feature = "serializable")]
    #[test]
    fn test_names_reverse_mapping_rebuild() {
        let mut original = Names::default();
        let id = Id::new();
        original.set_name(id, "TestPlayer", Profanity::Censor).unwrap();

        // Serialize and deserialize to test reverse mapping rebuild
        let serialized = serde_json::to_string(&original).unwrap();
        let deserialized: Names = serde_json::from_str(&serialized).unwrap();

        // Test that reverse mapping works
        assert_eq!(deserialized.get_id("TestPlayer"), Some(id));

        // Test that duplicate detection still works
        let mut names = deserialized;
        let new_id = Id::new();
        let result = names.set_name(new_id, "TestPlayer", Profanity::Censor);
        assert_eq!(result, Err(Error::Used));
    }

    #[test]
    fn test_error_display() {
        assert_eq!(Error::Used.to_string(), "name already in-use");
        assert_eq!(Error::Assigned.to_string(), "player has an existing name");
        assert_eq!(Error::Empty.to_string(), "name cannot be empty");
        assert_eq!(Error::Sinful.to_string(), "name is inappropriate");
        assert_eq!(Error::TooLong.to_string(), "name is too long");
    }

    #[test]
    fn test_names_case_sensitivity() {
        let mut names = Names::default();
        let id1 = Id::new();
        let id2 = Id::new();

        names.set_name(id1, "Player", Profanity::Censor).unwrap();

        // Different case should be allowed
        let result = names.set_name(id2, "player", Profanity::Censor);
        assert!(result.is_ok());

        assert_eq!(names.get_id("Player"), Some(id1));
        assert_eq!(names.get_id("player"), Some(id2));
    }

    #[test]
    fn test_names_unicode_support() {
        let mut names = Names::default();
        let id = Id::new();

        let unicode_name = "Плеер测试🎮";
        let result = names.set_name(id, unicode_name, Profanity::Censor);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), unicode_name);

        assert_eq!(names.get_name(&id), Some(unicode_name));
        assert_eq!(names.get_id(unicode_name), Some(id));
    }

    #[test]
    fn test_name_style_default() {
        let default_style = NameStyle::default();
        match default_style {
            NameStyle::Petname(count) => assert_eq!(count, 2),
            NameStyle::Roman(_) => panic!("Default should be Petname(2)"),
        }
    }

    #[test]
    fn test_name_style_roman_name_generation() {
        // Test Roman style with 2 words (no praenomen)
        let style_2 = NameStyle::Roman(2);
        let name_2 = style_2.get_name(&mut TestRng::new());
        assert_ne!(name_2, "");
        assert!(name_2.chars().next().unwrap().is_uppercase());

        // Test Roman style with 3 words (with praenomen)
        let style_3 = NameStyle::Roman(3);
        let name_3 = style_3.get_name(&mut TestRng::new());
        assert_ne!(name_3, "");
        assert!(name_3.chars().next().unwrap().is_uppercase());
    }

    #[test]
    fn test_name_style_petname_generation() {
        // Test Petname style with 2 words
        let style_2 = NameStyle::Petname(2);
        let name_2 = style_2.get_name(&mut TestRng::new());
        assert_ne!(name_2, "");
        // Should be title case after processing
        assert!(name_2.contains(' ')); // Should have multiple words

        // Test Petname style with 3 words
        let style_3 = NameStyle::Petname(3);
        let name_3 = style_3.get_name(&mut TestRng::new());
        assert_ne!(name_3, "");
        // Count spaces to verify word count (3 words = 2 spaces)
        assert_eq!(name_3.matches(' ').count(), 2);
    }

    #[test]
    fn test_naming_scheme_implementation() {
        let roman_style = NameStyle::Roman(2);
        let petname_style = NameStyle::Petname(2);

        // Test that NamingScheme trait works
        let roman_name = NamingScheme::get_name(&roman_style, &mut TestRng::new());
        let petname_name = NamingScheme::get_name(&petname_style, &mut TestRng::new());

        assert_ne!(roman_name, "");
        assert_ne!(petname_name, "");

        // Test plural name generation
        let roman_plural = roman_style.get_plural_name(&mut TestRng::new());
        let petname_plural = petname_style.get_plural_name(&mut TestRng::new());

        assert_ne!(roman_plural, "");
        assert_ne!(petname_plural, "");
    }

    #[test]
    fn names_that_differ_in_case_are_both_found() {
        let mut names = Names::with_prefix_index();
        let (upper, lower, searcher) = (Id::new(), Id::new(), Id::new());
        names.set_name(upper, "Bob", Profanity::Allow).unwrap();
        names.set_name(lower, "bob", Profanity::Allow).unwrap();
        assert_eq!(names.prefix_search("bo", searcher, 5), ["Bob", "bob"]);

        names.remove_name(&lower);
        assert_eq!(names.prefix_search("BOB", searcher, 5), ["Bob"]);
    }

    #[test]
    fn a_search_minds_no_case_in_any_alphabet() {
        let mut names = Names::with_prefix_index();
        for name in ["Анна", "Élodie", "Élise"] {
            names.set_name(Id::new(), name, Profanity::Allow).unwrap();
        }
        assert_eq!(names.prefix_search("ан", Id::new(), 5), ["Анна"]);
        assert_eq!(names.prefix_search("él", Id::new(), 5), ["Élise", "Élodie"]);
        assert_eq!(names.prefix_search("ÉLODIE", Id::new(), 5), ["Élodie"]);
    }

    #[test]
    fn a_name_that_looks_the_same_is_taken() {
        let mut names = Names::default();
        for name in ["Ann Lee", "Zoé"] {
            names.set_name(Id::new(), name, Profanity::Allow).unwrap();
        }
        for name in [
            "Ann  Lee",
            "Ann\u{A0}Lee",
            "An\u{200B}n Lee",
            "An\u{200D}n Lee",
            "\u{202E}Ann Lee",
            "Zoe\u{301}",
        ] {
            assert_eq!(
                names.set_name(Id::new(), name, Profanity::Allow),
                Err(Error::Used),
                "{name:?}"
            );
        }
        // Joiners that belong to the name stay in it.
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(
            names.set_name(Id::new(), family, Profanity::Allow).as_deref(),
            Ok(family)
        );
    }

    #[test]
    fn a_name_indexed_by_an_older_game_can_be_removed() {
        let mut names = Names::with_prefix_index();
        let (bob, searcher) = (Id::new(), Id::new());
        names.set_name(bob, "Bob", Profanity::Allow).unwrap();
        names.prefix_index = Some(BTreeMap::from([("bob".to_owned(), bob)]));
        assert_eq!(names.prefix_search("bo", searcher, 5), ["Bob"]);

        names.remove_name(&bob);
        assert_eq!(names.prefix_index, Some(BTreeMap::new()));
    }
}
