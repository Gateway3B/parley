// Copyright 2024 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::{
    boxed::Box,
    str::FromStr,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use std::path::Path;

use hashbrown::HashMap;
use roxmltree::{Document, Node};

use super::{
    FallbackKey, FamilyId, FamilyInfo, FamilyNameMap, GenericFamily, GenericFamilyMap, Language,
    Script, scan,
};
use crate::SourceKind;

// TODO: Use actual generic families here, where available, when fonts.xml is properly parsed.
//       system-ui should map to `variant="compact"` in some scripts during fallback resolution.
const DEFAULT_GENERIC_FAMILIES: &[(GenericFamily, &[&str])] = &[
    (
        GenericFamily::SansSerif,
        &["Roboto Flex", "Roboto", "Noto Sans"],
    ),
    (GenericFamily::Serif, &["Noto Serif"]),
    (GenericFamily::Monospace, &["monospace"]),
    (GenericFamily::Cursive, &["Dancing Script"]),
    (GenericFamily::Fantasy, &["Noto Serif"]),
    (
        GenericFamily::SystemUi,
        &["Roboto Flex", "Roboto", "Noto Sans"],
    ),
    (GenericFamily::Emoji, &["Noto Color Emoji"]),
    (GenericFamily::Math, &["Noto Sans Math", "Noto Sans"]),
];

pub(crate) struct SystemFonts {
    pub(crate) name_map: Arc<FamilyNameMap>,
    pub(crate) generic_families: Arc<GenericFamilyMap>,
    family_map: HashMap<FamilyId, FamilyInfo>,
    locale_fallback: Box<[(Language, FamilyId)]>,
    script_fallback: Box<[(Script, FamilyId)]>,
    /// Families that `fonts.xml` lists for any text, in its order: those with neither a name
    /// nor a language (symbols, for one), and the symbol fallbacks (`und-Zsym`). Android tries
    /// every fallback family in order for a character the others lack; segments are never of
    /// the symbol script, so these follow every other fallback.
    general_fallback: Box<[FamilyId]>,
}

/// The family of the font a `fonts.xml` `<font>` element names: by its `postScriptName`, or
/// failing that (Android 11 and earlier name only the file) by its file name and index.
fn font_family(
    font: &Node<'_, '_>,
    postscript_names: &HashMap<String, FamilyId>,
    file_families: &HashMap<(String, u32), FamilyId>,
) -> Option<FamilyId> {
    if let Some(family) = font
        .attribute("postScriptName")
        .and_then(|name| postscript_names.get(name))
    {
        return Some(*family);
    }
    let file = font.text()?.trim();
    let index = font
        .attribute("index")
        .and_then(|index| index.parse().ok())
        .unwrap_or(0);
    file_families.get(&(file.to_string(), index)).copied()
}

impl SystemFonts {
    pub(crate) fn new() -> Self {
        let android_root: String = std::env::var("ANDROID_ROOT").unwrap_or("/system".to_string());

        let scan::ScannedCollection {
            family_names: mut name_map,
            families: family_map,
            postscript_names,
            ..
        } = scan::ScannedCollection::from_paths(Path::new(&android_root).join("fonts").to_str(), 8);
        let mut generic_families = GenericFamilyMap::default();
        for (family, names) in DEFAULT_GENERIC_FAMILIES {
            generic_families.set(
                *family,
                names
                    .iter()
                    .filter_map(|name| name_map.get(name))
                    .map(|name| name.id()),
            );
        }

        // Families by the file name and index of their fonts.
        let mut file_families: HashMap<(String, u32), FamilyId> = HashMap::new();
        for (id, family) in &family_map {
            for font in family.fonts() {
                if let SourceKind::Path(path) = font.source().kind()
                    && let Some(name) = path.file_name().and_then(|name| name.to_str())
                {
                    file_families
                        .entry((name.to_string(), font.index()))
                        .or_insert(*id);
                }
            }
        }

        let mut locale_fallback = vec![];
        let mut script_fallback = vec![];
        let mut general_fallback: Vec<FamilyId> = vec![];

        // Try to get generic info from fonts.xml
        if let Ok(s) = std::fs::read_to_string(Path::new(&android_root).join("etc/fonts.xml"))
            && let Ok(doc) = Document::parse(s.clone().as_str())
        {
            let root = doc.root_element();
            if root.tag_name().name() == "familyset"
                || root
                    .attribute("version")
                    .is_some_and(|v| usize::from_str(v).is_ok_and(|x| x >= 21))
            {
                for child in root.children() {
                    match child.tag_name().name() {
                        "alias" => {
                            if let Some((name, to)) =
                                child.attribute("name").zip(child.attribute("to"))
                            {
                                if child.attribute("weight").is_some() {
                                    // weight aliases are an Android quirk and are not in­
                                    // teresting for use cases other than Android legacy.
                                    continue;
                                }
                                let to_n = name_map.get_or_insert(to);
                                name_map.add_alias(to_n.id(), name);
                            }
                        }
                        "family" => {
                            if let Some(name) = child.attribute("name") {
                                let f = name_map.get_or_insert(name);
                                let _id = f.id();
                                for _child in child.children() {
                                    // TODO: map using postScriptName when available other­
                                    //       wise use the file name, and perhaps if necess­
                                    //       ary (e.g. if it's a collection), do something
                                    //       smarter, or something dumb that meets expecta­
                                    //       tions on Android.
                                }
                            } else if let Some(langs) = child
                                .attribute("lang")
                                .map(|s| s.split(',').collect::<Vec<&str>>())
                            {
                                let (_has_for, hasnt_for): (Vec<Node<'_, '_>>, Vec<Node<'_, '_>>) =
                                    child
                                        .children()
                                        .partition(|c| c.attribute("fallbackFor").is_some());
                                {
                                    // general fallback families
                                    if let Some(family) = hasnt_for
                                        .iter()
                                        .filter(|font| font.tag_name().name() == "font")
                                        .find_map(|font| {
                                            font_family(font, &postscript_names, &file_families)
                                        })
                                        .as_ref()
                                    {
                                        for lang in langs {
                                            if let Some(scr) = lang.strip_prefix("und-") {
                                                if scr == "Zsym" {
                                                    general_fallback.push(*family);
                                                }
                                                // Undefined lang for script-only fallbacks
                                                script_fallback.push((
                                                    scr.parse().unwrap_or(Script::UNKNOWN),
                                                    *family,
                                                ));
                                            } else if let Ok(locale) = Language::parse(lang) {
                                                if let Some(scr) = locale
                                                    .script()
                                                    .and_then(|s| s.parse::<Script>().ok())
                                                {
                                                    // Also fallback for the script on its own
                                                    script_fallback.push((scr, *family));
                                                    if Script::from_bytes(*b"Hant") == scr {
                                                        // This works around ambiguous han char­
                                                        // acters going unmapped with current
                                                        // fallback code. This should be done in
                                                        // a locale-dependent manner, since that
                                                        // is the norm.
                                                        script_fallback.push((
                                                            Script::from_bytes(*b"Hani"),
                                                            *family,
                                                        ));
                                                    }
                                                }
                                                locale_fallback.push((locale, *family));
                                            }
                                        }
                                    }
                                }

                                // family-specific fallback families, currently unimplemented
                                // because it requires a GenericFamily to be plumbed through
                                // the `RangedStyle` `font_stack` from `resolve` where it is
                                // currently thrown away.
                                {}
                            } else if let Some(family) = child
                                .children()
                                .filter(|font| {
                                    font.tag_name().name() == "font"
                                        && font.attribute("fallbackFor").is_none()
                                })
                                .find_map(|font| {
                                    font_family(&font, &postscript_names, &file_families)
                                })
                            {
                                general_fallback.push(family);
                            }
                            // TODO: interpret variant="compact" without fallbackFor as a
                            //       fallback for system-ui, as falling back to a
                            //       variant="elegant" for system-ui can mess up a layout
                            //       in some scripts.
                        }
                        _ => {}
                    }
                }
            }
        }

        Self {
            name_map: Arc::new(name_map),
            generic_families: Arc::new(generic_families),
            family_map,
            locale_fallback: locale_fallback.into(),
            script_fallback: script_fallback.into(),
            general_fallback: general_fallback.into(),
        }
    }

    pub(crate) fn family(&self, id: FamilyId) -> Option<FamilyInfo> {
        self.family_map.get(&id).cloned()
    }

    /// The families to try, in order, for text the font stack does not cover.
    pub(crate) fn fallback(&self, key: impl Into<FallbackKey>) -> Vec<FamilyId> {
        let key: FallbackKey = key.into();
        let script = key.script();

        let primary = key
            .locale()
            .and_then(|locale| {
                self.locale_fallback
                    .iter()
                    .find(|(other, _)| locale == *other)
                    .map(|(_, fid)| *fid)
            })
            .or_else(|| {
                self.script_fallback
                    .iter()
                    .find(|(s, _)| script == *s)
                    .map(|(_, fid)| *fid)
            })
            .or_else(|| {
                self.generic_families
                    .get(GenericFamily::SansSerif)
                    .first()
                    .copied()
            });
        let mut families: Vec<FamilyId> = primary.into_iter().collect();
        for family in self.general_fallback.iter() {
            if !families.contains(family) {
                families.push(*family);
            }
        }
        families
    }
}
