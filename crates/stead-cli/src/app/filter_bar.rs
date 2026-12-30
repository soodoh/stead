//! What a page's rows are filtered by: the text searched for, and the options chosen of the
//! filters that the page offers. This is the state and what it shows. Which rows come through is
//! the page's own, since for some it is part of a request.

use crate::config::Filters;

/// A filter that a page offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter {
    /// Its name in [`Filters::chosen`].
    pub name: String,
    /// What it is called.
    pub title: String,
    /// What there is to choose.
    pub options: Vec<FilterOption>,
    /// Whether several options can be chosen at once.
    pub takes_many: bool,
    /// The option that holds while nothing is chosen. Choosing it takes any other choice back, so
    /// it is never in [`Filters::chosen`] and has no chip.
    pub default: Option<String>,
}

/// One choice of a [`Filter`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterOption {
    /// Its name in [`Filters::chosen`].
    pub name: String,
    /// What it is called.
    pub title: String,
}

impl Filter {
    /// A filter of which one option can be chosen, from each option's name and title.
    pub fn one(name: &str, title: &str, options: &[(&str, &str)]) -> Self {
        let options = options.iter().map(|(name, title)| FilterOption {
            name: (*name).to_owned(),
            title: (*title).to_owned(),
        });
        Self {
            name: name.to_owned(),
            title: title.to_owned(),
            options: options.collect(),
            takes_many: false,
            default: None,
        }
    }

    /// Like [`one`](Self::one), but several options can be chosen.
    pub fn many(name: &str, title: &str, options: &[(&str, &str)]) -> Self {
        Self {
            takes_many: true,
            ..Self::one(name, title, options)
        }
    }

    /// The same, with the option of this name for its default.
    pub fn with_default(self, option: &str) -> Self {
        Self {
            default: Some(option.to_owned()),
            ..self
        }
    }

    /// Whether `filters` has the option with this name chosen.
    pub fn is_chosen(&self, filters: &Filters, option: &str) -> bool {
        match filters.chosen.get(&self.name) {
            Some(chosen) => chosen.contains(option),
            None => self.default.as_deref() == Some(option),
        }
    }

    /// Chooses the option with this name, or takes the choice back.
    pub fn toggle(&self, filters: &mut Filters, option: &str) {
        if self.default.as_deref() == Some(option) {
            filters.chosen.remove(&self.name);
            return;
        }
        let chosen = filters.chosen.entry(self.name.clone()).or_default();
        if !chosen.remove(option) {
            if !self.takes_many {
                chosen.clear();
            }
            chosen.insert(option.to_owned());
        }
        if chosen.is_empty() {
            filters.chosen.remove(&self.name);
        }
    }
}

/// The filter bar over a page's rows. Without anything in it, it doesn't show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterBar {
    /// The text that is searched for.
    pub text: String,
    /// Whether the user is writing it.
    pub is_writing: bool,
    /// A chip for each filter with something chosen.
    pub chips: Vec<String>,
}

impl FilterBar {
    /// The bar for `filters` on a page that offers `offered`.
    pub fn new(offered: &[Filter], filters: &Filters, is_writing: bool) -> Self {
        let chips = offered.iter().filter_map(|filter| {
            let title_of = |name: &String| {
                let option = filter.options.iter().find(|option| option.name == *name);
                // One that isn't offered any more still filters.
                option.map_or(name.clone(), |option| option.title.clone())
            };
            let chosen = filters.chosen.get(&filter.name)?.iter();
            let titles: Vec<String> = chosen.map(title_of).collect();
            Some(format!("{}: {}", filter.title, titles.join(", ")))
        });
        Self {
            text: filters.text.clone(),
            is_writing,
            chips: chips.collect(),
        }
    }

    /// Whether there is anything to show.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && !self.is_writing && self.chips.is_empty()
    }
}
