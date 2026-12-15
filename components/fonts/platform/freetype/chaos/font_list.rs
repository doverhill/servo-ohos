/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fonts on chaos: the files in one directory, read once. There is no font
//! configuration service, so the generic families are the families shipped.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use log::warn;
use read_fonts::{FileRef, FontRef, TableProvider};
use servo_base::text::UnicodeBlockMethod;
use skrifa::{GlyphId, MetadataProvider};
use style::Atom;
use style::values::computed::font::GenericFontFamily;
use style::values::computed::{
    FontStyle as StyleFontStyle, FontWeight as StyleFontWeight, FontWidth as StyleFontWidth,
};

use crate::{
    FallbackFontSelectionOptions, FontIdentifier, FontTemplate, FontTemplateDescriptor,
    LocalFontIdentifier, LowercaseFontFamilyName,
};

/// Where the fonts are, unless `SERVO_FONT_DIRECTORY` says otherwise.
const FONT_DIRECTORY: &str = "/fonts";

/// The family each generic name means, if the directory has it; otherwise the first
/// proportional family there.
const GENERIC_FAMILIES: [(&str, &str); 3] = [
    ("serif", "Source Serif 4"),
    ("sans-serif", "Manrope"),
    ("monospace", "JuliaMono"),
];

/// The weights a font without a typographic family name may carry at the end of its
/// plain one, such as `Manrope ExtraLight`.
const WEIGHT_NAMES: [&str; 12] = [
    "Thin",
    "Hairline",
    "ExtraLight",
    "UltraLight",
    "Light",
    "Regular",
    "Medium",
    "SemiBold",
    "DemiBold",
    "ExtraBold",
    "UltraBold",
    "Heavy",
];

static FONT_LIST: LazyLock<FontList> = LazyLock::new(FontList::read);

/// One bit per Unicode block the font has at least one glyph in.
#[derive(Default)]
struct BlockSet([u64; 6]);

impl BlockSet {
    fn insert(&mut self, index: usize) {
        if let Some(word) = self.0.get_mut(index / 64) {
            *word |= 1 << (index % 64);
        }
    }

    fn contains(&self, index: usize) -> bool {
        self.0
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }
}

struct Font {
    path: String,
    face_index: u16,
    weight: StyleFontWeight,
    style: StyleFontStyle,
    width: StyleFontWidth,
    fixed_pitch: bool,
    blocks: BlockSet,
}

struct FontList {
    families: BTreeMap<String, Vec<Font>>,
}

impl FontList {
    fn read() -> FontList {
        let directory = std::env::var_os("SERVO_FONT_DIRECTORY")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(FONT_DIRECTORY));
        let mut families: BTreeMap<String, Vec<Font>> = BTreeMap::new();
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                warn!("No fonts: cannot read {}: {error}", directory.display());
                return FontList { families };
            },
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.extension().is_some_and(|extension| {
                    ["ttf", "otf", "ttc"]
                        .iter()
                        .any(|known| extension.eq_ignore_ascii_case(known))
                })
            })
            .collect();
        paths.sort();
        for path in paths {
            for (family, font) in fonts_in(&path) {
                families.entry(family).or_default().push(font);
            }
        }
        FontList { families }
    }

    fn generic(&self, name: &str) -> Option<&str> {
        let (_, wanted) = GENERIC_FAMILIES
            .iter()
            .find(|(generic, _)| generic.eq_ignore_ascii_case(name))?;
        self.families
            .keys()
            .find(|family| family.eq_ignore_ascii_case(wanted))
            .map(String::as_str)
            .or_else(|| self.proportional_first().next().map(|(family, _)| family))
    }

    /// Every family, the proportional ones before the fixed-pitch ones, so that text
    /// is set in a monospaced face only when the page asks or nothing else has the glyph.
    fn proportional_first(&self) -> impl Iterator<Item = (&str, &[Font])> {
        let families_with_pitch = |fixed_pitch: bool| {
            self.families
                .iter()
                .filter(move |(_, fonts)| {
                    fonts.iter().all(|font| font.fixed_pitch) == fixed_pitch
                })
                .map(|(family, fonts)| (family.as_str(), fonts.as_slice()))
        };
        families_with_pitch(false).chain(families_with_pitch(true))
    }

    fn family(&self, name: &str) -> Option<&[Font]> {
        let find = |wanted: &str| {
            self.families
                .iter()
                .find(|(family, _)| family.eq_ignore_ascii_case(wanted))
                .map(|(_, fonts)| fonts.as_slice())
        };
        find(name).or_else(|| find(self.generic(name)?))
    }
}

fn fonts_in(path: &Path) -> Vec<(String, Font)> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!("Cannot read the font {}: {error}", path.display());
            return Vec::new();
        },
    };
    match FileRef::new(&bytes) {
        Ok(FileRef::Font(font)) => describe(&font, path, 0).into_iter().collect(),
        Ok(FileRef::Collection(collection)) => collection
            .iter()
            .enumerate()
            .filter_map(|(index, font)| describe(&font.ok()?, path, index as u16))
            .collect(),
        Err(error) => {
            warn!("Not a font: {}: {error}", path.display());
            Vec::new()
        },
    }
}

/// The plain family name without the weight at its end, if it ends in one.
fn without_weight(family: &str) -> &str {
    match family.rsplit_once(' ') {
        Some((design, last))
            if WEIGHT_NAMES
                .iter()
                .any(|weight| weight.eq_ignore_ascii_case(last)) =>
        {
            design
        },
        _ => family,
    }
}

fn describe(font: &FontRef, path: &Path, face_index: u16) -> Option<(String, Font)> {
    /// The typographic family, which keeps every weight of a design together.
    const TYPOGRAPHIC_FAMILY: u16 = 16;
    const FAMILY: u16 = 1;

    let names = font.name().ok()?;
    let name = |wanted: u16| {
        names
            .name_record()
            .iter()
            .filter(|record| record.name_id().to_u16() == wanted)
            .find_map(|record| Some(record.string(names.string_data()).ok()?.to_string()))
    };
    let family = name(TYPOGRAPHIC_FAMILY)
        .or_else(|| Some(without_weight(&name(FAMILY)?).to_owned()))?;

    let os2 = font.os2().ok();
    let post = font.post().ok();
    let italic = post
        .as_ref()
        .is_some_and(|post| post.italic_angle() != 0_i32.into());
    let fixed_pitch = post.is_some_and(|post| post.is_fixed_pitch() != 0);
    let mut blocks = BlockSet::default();
    for (codepoint, glyph) in font.charmap().mappings() {
        if glyph == GlyphId::NOTDEF {
            continue;
        }
        if let Some(block) = char::from_u32(codepoint).and_then(|character| character.block()) {
            blocks.insert(block as usize);
        }
    }
    Some((
        family,
        Font {
            path: path.to_str()?.to_owned(),
            face_index,
            weight: os2.as_ref().map_or(StyleFontWeight::NORMAL, |table| {
                StyleFontWeight::from_float(table.us_weight_class() as f32)
            }),
            style: if italic {
                StyleFontStyle::ITALIC
            } else {
                StyleFontStyle::NORMAL
            },
            // 1 to 4 are the condensed classes, 5 is normal.
            width: match os2.as_ref().map(|table| table.us_width_class()) {
                Some(1..=4) => StyleFontWidth::CONDENSED,
                _ => StyleFontWidth::NORMAL,
            },
            fixed_pitch,
            blocks,
        },
    ))
}

pub(crate) fn for_each_available_family<F>(mut callback: F)
where
    F: FnMut(&str),
{
    for family in FONT_LIST.families.keys() {
        callback(family);
    }
    if !FONT_LIST.families.is_empty() {
        for (generic, _) in GENERIC_FAMILIES {
            callback(generic);
        }
    }
}

pub(crate) fn for_each_variation<F>(family_name: &str, mut callback: F)
where
    F: FnMut(FontTemplate),
{
    for font in FONT_LIST.family(family_name).unwrap_or_default() {
        callback(FontTemplate::new(
            FontIdentifier::Local(LocalFontIdentifier {
                path: Atom::from(font.path.as_str()),
                face_index: font.face_index,
                named_instance_index: 0,
            }),
            FontTemplateDescriptor::new(font.weight, font.width, font.style),
            None,
        ));
    }
}

pub fn fallback_font_families(options: FallbackFontSelectionOptions) -> Vec<&'static str> {
    let block = options.character.block().map(|block| block as usize);
    FONT_LIST
        .proportional_first()
        .filter(|(_, fonts)| {
            block.is_none_or(|block| fonts.iter().any(|font| font.blocks.contains(block)))
        })
        .map(|(family, _)| family)
        .collect()
}

pub(crate) fn default_system_generic_font_family(
    generic: GenericFontFamily,
) -> LowercaseFontFamilyName {
    match generic {
        GenericFontFamily::Serif => "serif",
        GenericFontFamily::Monospace => "monospace",
        _ => "sans-serif",
    }
    .into()
}
