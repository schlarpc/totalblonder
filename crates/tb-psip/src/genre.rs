//! Genres of an event: the Categorical Genre Code Assignments (A/65 §6.7.2 Table 6.20,
//! p.58–59) and the set a `genre_descriptor` carries (A/65 §6.9.13 Table 6.38, p.78–79).
//!
//! A [`Genre`] can only hold a code the table assigns (0x20–0xAD); the "basic" group is
//! 0x20–0x26, the "detail" group 0x27–0xAD (p.59). The ranges the DCC Selection Code Table
//! may extend (0x01–0x1F, 0xAE–0xFE) are not used: this crate sends no DCCSCT. [`Genres`]
//! holds 1 to 31 distinct genres, what `attribute_count` allows (p.79).

/// The names of Table 6.20, index `code - 0x20`, as the table spells them.
const NAMES: [&str; 0xAE - 0x20] = [
    "Education",
    "Entertainment",
    "Movie",
    "News",
    "Religious",
    "Sports",
    "Other",
    "Action",
    "Advertisement",
    "Animated",
    "Anthology",
    "Automobile",
    "Awards",
    "Baseball",
    "Basketball",
    "Bulletin",
    "Business",
    "Classical",
    "College",
    "Combat",
    "Comedy",
    "Commentary",
    "Concert",
    "Consumer",
    "Contemporary",
    "Crime",
    "Dance",
    "Documentary",
    "Drama",
    "Elementary",
    "Erotica",
    "Exercise",
    "Fantasy",
    "Farm",
    "Fashion",
    "Fiction",
    "Food",
    "Football",
    "Foreign",
    "Fund Raiser",
    "Game/Quiz",
    "Garden",
    "Golf",
    "Government",
    "Health",
    "High School",
    "History",
    "Hobby",
    "Hockey",
    "Home",
    "Horror",
    "Information",
    "Instruction",
    "International",
    "Interview",
    "Language",
    "Legal",
    "Live",
    "Local",
    "Math",
    "Medical",
    "Meeting",
    "Military",
    "Miniseries",
    "Music",
    "Mystery",
    "National",
    "Nature",
    "Police",
    "Politics",
    "Premier",
    "Prerecorded",
    "Product",
    "Professional",
    "Public",
    "Racing",
    "Reading",
    "Repair",
    "Repeat",
    "Review",
    "Romance",
    "Science",
    "Series",
    "Service",
    "Shopping",
    "Soap Opera",
    "Special",
    "Suspense",
    "Talk",
    "Technical",
    "Tennis",
    "Travel",
    "Variety",
    "Video",
    "Weather",
    "Western",
    "Art",
    "Auto Racing",
    "Aviation",
    "Biography",
    "Boating",
    "Bowling",
    "Boxing",
    "Cartoon",
    "Children",
    "Classic Film",
    "Community",
    "Computers",
    "Country Music",
    "Court",
    "Extreme Sports",
    "Family",
    "Financial",
    "Gymnastics",
    "Headlines",
    "Horse Racing",
    "Hunting/Fishing/Outdoors",
    "Independent",
    "Jazz",
    "Magazine",
    "Motorcycle Racing",
    "Music/Film/Books",
    "News-International",
    "News-Local",
    "News-National",
    "News-Regional",
    "Olympics",
    "Original",
    "Performing Arts",
    "Pets/Animals",
    "Pop",
    "Rock & Roll",
    "Sci-Fi",
    "Self Improvement",
    "Sitcom",
    "Skating",
    "Skiing",
    "Soccer",
    "Track/Field",
    "True",
    "Volleyball",
    "Wrestling",
];

/// A genre of Table 6.20.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Genre(u8);

impl Genre {
    /// Education (basic).
    pub const EDUCATION: Genre = Genre(0x20);
    /// Entertainment (basic).
    pub const ENTERTAINMENT: Genre = Genre(0x21);
    /// Movie (basic).
    pub const MOVIE: Genre = Genre(0x22);
    /// News (basic).
    pub const NEWS: Genre = Genre(0x23);
    /// Religious (basic).
    pub const RELIGIOUS: Genre = Genre(0x24);
    /// Sports (basic).
    pub const SPORTS: Genre = Genre(0x25);
    /// Other (basic).
    pub const OTHER: Genre = Genre(0x26);

    /// The genre of `code`, if Table 6.20 assigns it.
    pub const fn new(code: u8) -> Option<Genre> {
        if code >= 0x20 && code <= 0xAD {
            Some(Genre(code))
        } else {
            None
        }
    }

    /// The genre Table 6.20 names `name` (ASCII case and surrounding spaces ignored).
    pub fn named(name: &str) -> Option<Genre> {
        let n = name.trim();
        NAMES
            .iter()
            .position(|x| x.eq_ignore_ascii_case(n))
            .map(|i| Genre(0x20 + i as u8))
    }

    /// The code.
    pub const fn code(self) -> u8 {
        self.0
    }

    /// Its name in Table 6.20.
    pub fn name(self) -> &'static str {
        NAMES[usize::from(self.0 - 0x20)]
    }

    /// Of the "basic" group, 0x20–0x26 (p.59): the general category of a program.
    pub const fn is_basic(self) -> bool {
        self.0 <= 0x26
    }
}

/// The attributes of one `genre_descriptor`: 1 to 31 distinct genres, in the order given.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Genres(Vec<Genre>);

impl Genres {
    /// The most attributes (`attribute_count` is 5 bits, 1–31).
    pub const MAX: usize = 31;

    /// `genres` without repeats, the first of each kept; `None` if none is left or more than
    /// [`Genres::MAX`] are.
    pub fn new(genres: impl IntoIterator<Item = Genre>) -> Option<Genres> {
        let mut v: Vec<Genre> = Vec::new();
        for g in genres {
            if !v.contains(&g) {
                v.push(g);
            }
        }
        (!v.is_empty() && v.len() <= Self::MAX).then_some(Genres(v))
    }

    /// The genres.
    pub fn genres(&self) -> &[Genre] {
        &self.0
    }

    /// The descriptor's body: reserved `111`, attribute_count, the attributes.
    pub fn body(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(1 + self.0.len());
        b.push(0xE0 | self.0.len() as u8);
        b.extend(self.0.iter().map(|g| g.0));
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table() {
        // spot checks against the printed table, first and last of each column
        for (code, name) in [
            (0x20, "Education"),
            (0x26, "Other"),
            (0x27, "Action"),
            (0x44, "Food"),
            (0x45, "Football"),
            (0x4E, "History"),
            (0x4F, "Hobby"),
            (0x75, "Soap Opera"),
            (0x76, "Special"),
            (0x7F, "Western"),
            (0x80, "Art"),
            (0xA6, "Sitcom"),
            (0xA7, "Skating"),
            (0xAD, "Wrestling"),
        ] {
            assert_eq!(Genre::new(code).unwrap().name(), name, "{code:#x}");
            assert_eq!(Genre::named(name), Genre::new(code));
        }
        assert_eq!(Genre::named(" sci-fi "), Genre::new(0xA4));
        assert!(Genre::named("Animation").is_none());
        for c in [0x00, 0x01, 0x1F, 0xAE, 0xFE, 0xFF] {
            assert!(Genre::new(c).is_none(), "{c:#x}");
        }
        assert!(Genre::MOVIE.is_basic() && !Genre::named("Action").unwrap().is_basic());
        // every name once
        for (i, n) in NAMES.iter().enumerate() {
            assert_eq!(NAMES.iter().position(|x| x == n), Some(i), "{n}");
        }
    }

    #[test]
    fn a_set() {
        let g = Genres::new([Genre::NEWS, Genre::new(0x7E).unwrap(), Genre::NEWS]).unwrap();
        assert_eq!(g.body(), [0xE2, 0x23, 0x7E]);
        assert!(Genres::new([]).is_none());
        assert!(Genres::new((0x20..0x40).filter_map(Genre::new)).is_none());
        assert_eq!(
            Genres::new((0x20..0x3F).filter_map(Genre::new))
                .unwrap()
                .body()[0],
            0xE0 | 31
        );
    }
}
