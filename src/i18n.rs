//! Translations and number formats, by the system's locale.
//!
//! A stub: browse's fixed text (key hints, help, prompts) in Spanish
//! (Mexico), keyed by the English text, gettext-style. Messages built with
//! `format!` stay English for now, and so does `--help`. `WPAL_LANG=en`
//! (or `es-MX`) overrides the system's choice.

use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Lang {
    En,
    Es,
}

struct Locale {
    lang: Lang,
    /// Between groups of three digits: `1,234` or `1.234`.
    group: char,
}

fn locale() -> &'static Locale {
    // R101: `OnceLock` computes a value the first time it's asked for, then
    // hands out the same one, safely across threads. A lazy global.
    static LOCALE: OnceLock<Locale> = OnceLock::new();
    LOCALE.get_or_init(|| {
        let tag = std::env::var("WPAL_LANG")
            .ok()
            .filter(|t| !t.is_empty())
            .or_else(sys_locale::get_locale)
            .unwrap_or_default();
        parse(&tag)
    })
}

/// `es-MX`, `es_MX.UTF-8`, `de-DE`, `C`...
fn parse(tag: &str) -> Locale {
    let tag = tag.split(['.', '@']).next().unwrap_or("");
    let mut parts = tag.split(['-', '_']);
    let lang = parts.next().unwrap_or("").to_ascii_lowercase();
    let region = parts.next().unwrap_or("").to_ascii_uppercase();
    Locale {
        lang: if lang == "es" { Lang::Es } else { Lang::En },
        group: group_separator(&lang, &region),
    }
}

/// What most of each language's speakers write between thousands. Where
/// that's a space, a no-break one, so a number never splits across lines.
fn group_separator(lang: &str, region: &str) -> char {
    match lang {
        // Mexico, the US and Central America write 1,234; Spain and most of
        // South America 1.234.
        "es" => match region {
            "MX" | "US" | "PR" | "DO" | "GT" | "HN" | "NI" | "PA" | "SV" | "" => ',',
            _ => '.',
        },
        "de" | "it" | "nl" | "da" | "id" | "tr" | "el" | "ro" | "hr" | "sl" | "sr" | "vi" => '.',
        "pt" if region == "BR" => '.',
        "fr" | "ru" | "pl" | "sv" | "nb" | "nn" | "no" | "fi" | "cs" | "sk" | "uk" | "hu"
        | "bg" | "et" | "lv" | "lt" | "pt" => '\u{a0}',
        _ => ',',
    }
}

/// A count with its thousands grouped the local way: `12,345`.
pub fn count(n: usize) -> String {
    grouped(n, locale().group)
}

fn grouped(n: usize, sep: char) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(d);
    }
    out
}

/// The text in the user's language, if there's a translation; else as is.
pub fn tr(en: &'static str) -> &'static str {
    match locale().lang {
        Lang::En => en,
        Lang::Es => es(en).unwrap_or(en),
    }
}

/// Spanish (Mexico).
fn es(en: &str) -> Option<&'static str> {
    Some(match en {
        // Status bar hints.
        "add/remove" => "agregar/quitar",
        "crop" => "recortar",
        "view" => "vista",
        "hide" => "ocultar",
        "set" => "colección",
        "sets" => "colecciones",
        "display" => "pantalla",
        "source" => "fuente",
        "column" => "columna",
        "filter" => "filtrar",
        "filtered" => "filtrado",
        "unfilter" => "quitar filtro",
        "keys" => "teclas",
        "quit" => "salir",
        // Help.
        "move, top, bottom" => "mover, inicio, final",
        "half / full page" => "media página / página completa",
        "add/remove in set + display" => "agregar/quitar en colección + pantalla",
        "reorder within set" => "reordenar dentro de la colección",
        "column; / filters by it" => "columna; / filtra por ella",
        "in this set / in another set" => "en esta colección / en otra",
        "looks like one in this set / like another image" => {
            "se parece a una de esta colección / a otra imagen"
        }
        "on this display's wallpaper now (KDE Plasma)" => {
            "en el fondo de esta pantalla ahora (KDE Plasma)"
        }
        "crop: hjkl move (HJKL far), 0 center, space keep + add, esc keep" => {
            "recorte: hjkl mover (HJKL lejos), 0 centrar, espacio guardar + agregar, esc guardar"
        }
        "previous/next set" => "colección anterior/siguiente",
        "sets panel" => "panel de colecciones",
        "new / rename+retag / delete set" => "nueva / renombrar+etiquetar / borrar colección",
        "view: crop frames on every image, then as screens show it, then off" => {
            "vista: marcos de recorte en cada imagen, luego como la muestra la pantalla, luego nada"
        }
        "next display" => "siguiente pantalla",
        "cycle source" => "cambiar fuente",
        "only this set (in order)" => "solo esta colección (en orden)",
        "filter; on a mark column: only marked rows; esc clears" => {
            "filtrar; en una columna de marcas: solo filas marcadas; esc limpia"
        }
        "click selects, wheel scrolls" => "clic selecciona, la rueda desplaza",
        "quit (syncs if changed)" => "salir (sincroniza si hubo cambios)",
        " keys " => " teclas ",
        " sets " => " colecciones ",
        " j/k pick  n new  r rename  D delete  enter done " => {
            " j/k elegir  n nueva  r renombrar  D borrar  enter listo "
        }
        // Header, prompts and the preview.
        "no sets" => "sin colecciones",
        "source: " => "fuente: ",
        "all" => "todas",
        "in set" => "en colección",
        "frames" => "marcos",
        "as shown" => "como se ve",
        " of " => " de ",
        "loading" => "cargando",
        "new set: " => "nueva colección: ",
        "rename: " => "renombrar: ",
        "   Name #tag #tag" => "   Nombre #etiqueta #etiqueta",
        "   enter keeps it, esc clears" => "   enter lo deja, esc lo limpia",
        "delete " => "¿borrar ",
        "? y/n" => "? y/n",
        "   space: keep + add to set  esc: keep" => "   espacio: guardar + agregar  esc: guardar",
        "   h l move  H L far  0 center" => "   h l mover  H L lejos  0 centrar",
        "   j k move  J K far  0 center" => "   j k mover  J K lejos  0 centrar",
        "   hjkl move  HJKL far  0 center" => "   hjkl mover  HJKL lejos  0 centrar",
        "fits exactly: nothing to crop" => "cabe exacto: nada que recortar",
        "no set yet: press n" => "aún no hay colecciones: presiona n",
        "not in this set" => "no está en esta colección",
        "in a set: remove it from every set first" => {
            "está en una colección: quítala de todas primero"
        }
        "hidden:" => "oculta:",
        "hide " => "¿ocultar ",
        "? enter hides, esc cancels" => "? enter la oculta, esc cancela",
        "   (to unhide: wpal config)" => "   (para mostrarla otra vez: wpal config)",
        "hide this image (listed in palette.toml's [hidden])" => {
            "ocultar esta imagen (queda en [hidden] de palette.toml)"
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_locale_tags() {
        let l = parse("es_MX.UTF-8");
        assert_eq!((l.lang, l.group), (Lang::Es, ','));
        let l = parse("es-ES");
        assert_eq!((l.lang, l.group), (Lang::Es, '.'));
        let l = parse("de_DE@euro");
        assert_eq!((l.lang, l.group), (Lang::En, '.'));
        assert_eq!(parse("fr-FR").group, '\u{a0}');
        let l = parse("C");
        assert_eq!((l.lang, l.group), (Lang::En, ','));
        assert_eq!(parse("").group, ',');
    }

    #[test]
    fn groups_thousands() {
        assert_eq!(grouped(0, ','), "0");
        assert_eq!(grouped(999, ','), "999");
        assert_eq!(grouped(1_000, ','), "1,000");
        assert_eq!(grouped(1_234_567, '.'), "1.234.567");
    }

    #[test]
    fn every_spanish_key_is_used() {
        // A translation whose English moved on would never show: catch it.
        let src = include_str!("browse.rs");
        let table = include_str!("i18n.rs");
        let start = table.find("fn es(").unwrap();
        let end = table.find("_ => return None").unwrap();
        for line in table[start..end].lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix('"')
                && let Some((en, _)) = rest.split_once("\" =>")
            {
                assert!(src.contains(&format!("\"{en}\"")), "unused: {en:?}");
            }
        }
    }
}
