//! What a Mac types when Option isn't sent as Alt.

/// The character that Option composes with each letter and digit on the US layout. Other layouts
/// compose others, and nothing tells the layout.
const COMPOSED: &[(char, char)] = &[
    ('a', 'å'),
    ('b', '∫'),
    ('c', 'ç'),
    ('d', '∂'),
    ('e', '´'),
    ('f', 'ƒ'),
    ('g', '©'),
    ('h', '˙'),
    ('i', 'ˆ'),
    ('j', '∆'),
    ('k', '˚'),
    ('l', '¬'),
    ('m', 'µ'),
    ('n', '˜'),
    ('o', 'ø'),
    ('p', 'π'),
    ('q', 'œ'),
    ('r', '®'),
    ('s', 'ß'),
    ('t', '†'),
    ('u', '¨'),
    ('v', '√'),
    ('w', '∑'),
    ('x', '≈'),
    ('y', '¥'),
    ('z', 'Ω'),
    ('A', 'Å'),
    ('B', 'ı'),
    ('C', 'Ç'),
    ('D', 'Î'),
    ('E', '´'),
    ('F', 'Ï'),
    ('G', '˝'),
    ('H', 'Ó'),
    ('I', 'ˆ'),
    ('J', 'Ô'),
    // The Apple logo.
    ('K', '\u{f8ff}'),
    ('L', 'Ò'),
    ('M', 'Â'),
    ('N', '˜'),
    ('O', 'Ø'),
    ('P', '∏'),
    ('Q', 'Œ'),
    ('R', '‰'),
    ('S', 'Í'),
    ('T', 'ˇ'),
    ('U', '¨'),
    ('V', '◊'),
    ('W', '„'),
    ('X', '˛'),
    ('Y', 'Á'),
    ('Z', '¸'),
    ('1', '¡'),
    ('2', '™'),
    ('3', '£'),
    ('4', '¢'),
    ('5', '∞'),
    ('6', '§'),
    ('7', '¶'),
    ('8', '•'),
    ('9', 'ª'),
];

/// The letters and digits that compose `typed` with Option.
pub(super) fn composed_from(typed: char) -> impl Iterator<Item = char> {
    COMPOSED
        .iter()
        .filter(move |(_, composed)| *composed == typed)
        .map(|(plain, _)| *plain)
}

/// Whether people type `typed` on purpose: it is a letter of some language, or a sign that some
/// keyboard has a key for.
pub(super) fn is_ordinary(typed: char) -> bool {
    typed.is_alphabetic() || "¡™£¢§¶•©®¥´¨¸„".contains(typed)
}
