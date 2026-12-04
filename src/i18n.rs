//! Minimal, dependency-free i18n: a static translation table plus a
//! lookup function, no external tooling (no `msgfmt`/gettext build step,
//! nothing that could complicate an offline Flatpak build). Deliberately
//! not the full Fluent/gettext machinery — this app's UI text is almost
//! entirely short, static strings, which a plain table handles fine.
//!
//! Language changes take effect on next launch, not live: doing it live
//! would mean walking every widget in the tree and re-setting its
//! text/tooltip by hand (or tearing down and rebuilding the whole UI),
//! for a feature most users touch once. Many established apps make the
//! same tradeoff for exactly that reason.
//!
//! Documentation, code comments, and the About dialog stay English-only
//! regardless of the selected UI language — this covers user-facing
//! interface text only.
//!
//! **The Russian is not in this file**: no file of code holds Cyrillic.
//! It is `i18n.ru.txt` beside it, one `key = text` line for
//! each key of the table, compiled in by `include_str!`; English and
//! Spanish are Latin letters and stay in the table. Three languages:
//! English, Russian and Spanish. The tests below hold
//! every key to exactly one line there, and every line to a key.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(from = "String")]
pub enum Language {
    #[default]
    English,
    Russian,
    Spanish,
}

/// The language a saved session names. A session saved by an older
/// version may name German, French or Portuguese, which the player does
/// not have; such a name is read as English rather than refused:
/// `serde_json` abandons the whole session over one value it cannot
/// read, the folders and the queue with it.
impl From<String> for Language {
    fn from(saved: String) -> Language {
        match saved.as_str() {
            "Russian" => Language::Russian,
            "Spanish" => Language::Spanish,
            _ => Language::English,
        }
    }
}

impl Language {
    pub fn all() -> &'static [Language] {
        &[Language::English, Language::Russian, Language::Spanish]
    }

    /// Stable short id used as the settings-menu action target — not
    /// shown to the user, just needs to round-trip through `from_id`.
    pub fn id(self) -> &'static str {
        match self {
            Language::English => "en",
            Language::Russian => "ru",
            Language::Spanish => "es",
        }
    }

    pub fn from_id(id: &str) -> Option<Language> {
        Language::all().iter().copied().find(|l| l.id() == id)
    }

    /// Name shown *in that language itself* — so a user who can't read
    /// the current UI language yet can still recognize their own in the
    /// picker.
    pub fn native_name(self) -> &'static str {
        tr(self, "language.name")
    }
}

struct Entry {
    key: &'static str,
    en: &'static str,
    es: &'static str,
}

/// Look up `key` in the given language, falling back to the key itself
/// (not English) if somehow missing — makes a missing translation
/// obvious and debuggable rather than silently swapping languages.
pub fn tr(lang: Language, key: &str) -> &str {
    match TABLE.iter().find(|e| e.key == key) {
        Some(e) => match lang {
            Language::English => e.en,
            Language::Russian => russian(key).unwrap_or(key),
            Language::Spanish => e.es,
        },
        None => key,
    }
}

/// The Russian, out of the code: `i18n.ru.txt`, one `key = text` line each.
static RUSSIAN: &str = include_str!("i18n.ru.txt");

/// The text on `key`'s line of `i18n.ru.txt`, everything after its " = ".
fn russian(key: &str) -> Option<&'static str> {
    RUSSIAN.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix(" = "))
}

/// Russian has three plural forms (1 track / 2 tracks / 5 tracks are all
/// grammatically different), unlike English and Spanish, which just
/// distinguish singular from plural. This picks the right
/// Russian word given a count; `one`/`few`/`many` are the three forms in
/// nominative singular / genitive singular / genitive plural form, e.g.
/// ("trek", "treka", "trekov"), transliterated here.
fn russian_plural_form<'a>(n: usize, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let n100 = n % 100;
    let n10 = n % 10;
    if (11..=14).contains(&n100) {
        many
    } else if n10 == 1 {
        one
    } else if (2..=4).contains(&n10) {
        few
    } else {
        many
    }
}

/// "N tracks"-style count formatting for each language's own plural
/// rules — English and Spanish are singular-vs-plural, Russian needs its
/// three forms. `prefix`
/// is a translation key prefix; the table carries `<prefix>.one`/
/// `.few`/`.many` for Russian and `<prefix>.one`/`.other` for the rest.
fn count_noun(lang: Language, n: usize, prefix: &str) -> String {
    match lang {
        Language::Russian => {
            let one = tr(lang, &format!("{prefix}.one")).to_string();
            let few = tr(lang, &format!("{prefix}.few")).to_string();
            let many = tr(lang, &format!("{prefix}.many")).to_string();
            russian_plural_form(n, &one, &few, &many).to_string()
        }
        // Named one by one rather than caught by `_`. These really do
        // share the same rule — one form at exactly 1, another otherwise —
        // but plural rules are language-specific in ways that are easy to
        // get wrong from a distance (Polish has three forms, Arabic six).
        // Written this way, adding a seventh language stops compiling here
        // until somebody says which rule it follows, instead of quietly
        // handing it English grammar.
        Language::English | Language::Spanish => {
            let key = if n == 1 { format!("{prefix}.one") } else { format!("{prefix}.other") };
            tr(lang, &key).to_string()
        }
    }
}

/// The same, after a preposition — "dlya 2 trekov", "iz 21 treka"
/// ("for 2 tracks", "of 21 tracks"; transliterated here) —
/// where Russian wants the genitive: the singular genitive after a
/// number ending in 1, the plural genitive after every other. Given the
/// bare-number form instead, it said "dlya 2 treka" and "iz 1 trek".
/// Every other language here has no case to change.
fn count_noun_after_preposition(lang: Language, n: usize, prefix: &str) -> String {
    match lang {
        Language::Russian => {
            let singular = n % 10 == 1 && n % 100 != 11;
            tr(lang, &format!("{prefix}.{}", if singular { "few" } else { "many" })).to_string()
        }
        Language::English | Language::Spanish => count_noun(lang, n, prefix),
    }
}

/// "N artists, M tracks" (or "Library is empty") for the header subtitle.
pub fn library_subtitle(lang: Language, artists: usize, tracks: usize) -> String {
    if tracks == 0 {
        return tr(lang, "subtitle.empty").to_string();
    }
    let artist_word = count_noun(lang, artists, "noun.artist");
    let track_word = count_noun(lang, tracks, "noun.track");
    tr(lang, "subtitle.format")
        .replace("{artists}", &artists.to_string())
        .replace("{artist_word}", &artist_word)
        .replace("{tracks}", &tracks.to_string())
        .replace("{track_word}", &track_word)
}

/// "N tracks", the number and its word, for the grey lines under the
/// library's rows.
fn tracks_phrase(lang: Language, tracks: usize) -> String {
    format!("{tracks} {}", count_noun(lang, tracks, "noun.track"))
}

/// The grey line under an artist in the library: "3 albums · 42 tracks",
/// or only the tracks for an artist whose tracks sit in no album.
pub fn artist_detail(lang: Language, albums: usize, tracks: usize) -> String {
    match albums {
        0 => tracks_phrase(lang, tracks),
        _ => format!("{albums} {} · {}", count_noun(lang, albums, "noun.album"), tracks_phrase(lang, tracks)),
    }
}

/// The grey line under an album: "1998 · 11 tracks", the year only when
/// the folder's name has one.
pub fn album_detail(lang: Language, year: Option<u32>, tracks: usize) -> String {
    match year {
        Some(year) => format!("{year} · {}", tracks_phrase(lang, tracks)),
        None => tracks_phrase(lang, tracks),
    }
}

/// "Remove N tracks from the library?" for the delete confirmation.
pub fn remove_confirm_message(lang: Language, n: usize) -> String {
    if n == 1 {
        tr(lang, "delete.confirm_one").to_string()
    } else {
        let track_word = count_noun(lang, n, "noun.track");
        tr(lang, "delete.confirm_many").replace("{n}", &n.to_string()).replace("{track_word}", &track_word)
    }
}

/// "Found N tracks with incomplete metadata…" for the tag-fill banner.
pub fn tag_scan_found_message(lang: Language, n: usize) -> String {
    if n == 1 {
        return tr(lang, "tagscan.found_one").to_string();
    }
    let track_word = count_noun(lang, n, "noun.track");
    tr(lang, "tagscan.found_many").replace("{n}", &n.to_string()).replace("{track_word}", &track_word)
}

/// "Complete tags/cover for N tracks from MusicBrainz?" for the explicit
/// write-confirmation dialog (separate from `tag_scan_found_message`,
/// which is the banner's own initial question — this is the *second*,
/// dedicated confirmation gate right before anything is actually
/// written).
pub fn write_confirm_question(lang: Language, n: usize) -> String {
    if n == 1 {
        return tr(lang, "writeconfirm.question_one").to_string();
    }
    let track_word = count_noun_after_preposition(lang, n, "noun.track");
    tr(lang, "writeconfirm.question_many").replace("{n}", &n.to_string()).replace("{track_word}", &track_word)
}

/// "Completing tags… (X/Y)" progress text for the tag-fill banner.
pub fn tag_fill_progress(lang: Language, done: usize, total: usize) -> String {
    tr(lang, "tagscan.progress").replace("{done}", &done.to_string()).replace("{total}", &total.to_string())
}

/// "Tags completed for N of M tracks." completion text.
pub fn tag_fill_done(lang: Language, done: usize, total: usize) -> String {
    let track_word = count_noun_after_preposition(lang, total, "noun.track");
    tr(lang, "tagscan.done").replace("{done}", &done.to_string()).replace("{total}", &total.to_string()).replace("{track_word}", &track_word)
}

#[rustfmt::skip]
static TABLE: &[Entry] = &[
    // --- The language picker: each language's name in itself ---
    Entry { key: "language.name", en: "English", es: "Español" },

    // --- Header bar ---
    Entry { key: "subtitle.empty", en: "Library is empty", es: "La biblioteca está vacía" },
    Entry { key: "empty.title", en: "No music yet", es: "Todavía no hay música" },
    Entry { key: "empty.body", en: "Add a folder of music, or drag one here. Your library is exactly your Artist/Album/Track folder structure — nothing is copied, moved, or renamed.", es: "Añade una carpeta de música, o arrastra una aquí. Tu biblioteca es exactamente tu estructura de carpetas Artista/Álbum/Pista: nada se copia, se mueve ni se renombra." },
    Entry { key: "empty.button", en: "Add a Folder", es: "Añadir una carpeta" },
    Entry { key: "subtitle.format", en: "{artists} {artist_word}, {tracks} {track_word}", es: "{artists} {artist_word}, {tracks} {track_word}" },
    Entry { key: "noun.artist.one", en: "artist", es: "artista" },
    Entry { key: "noun.artist.few", en: "artists", es: "artistas" },
    Entry { key: "noun.artist.many", en: "artists", es: "artistas" },
    Entry { key: "noun.artist.other", en: "artists", es: "artistas" },
    Entry { key: "noun.track.one", en: "track", es: "pista" },
    Entry { key: "noun.track.few", en: "tracks", es: "pistas" },
    Entry { key: "noun.track.many", en: "tracks", es: "pistas" },
    Entry { key: "noun.track.other", en: "tracks", es: "pistas" },
    Entry { key: "library.no_artist", en: "Unknown Artist", es: "Artista desconocido" },
    Entry { key: "library.no_album", en: "Unknown Album", es: "Álbum desconocido" },
    Entry { key: "noun.album.one", en: "album", es: "álbum" },
    Entry { key: "noun.album.few", en: "albums", es: "álbumes" },
    Entry { key: "noun.album.many", en: "albums", es: "álbumes" },
    Entry { key: "noun.album.other", en: "albums", es: "álbumes" },

    // --- Header bar buttons ---
    Entry { key: "tooltip.add_folder", en: "Add folder to library", es: "Añadir carpeta a la biblioteca" },
    Entry { key: "menu.open_playlist", en: "Open playlist (.m3u)…", es: "Abrir lista de reproducción (.m3u)…" },
    Entry { key: "menu.shuffle_library", en: "Shuffle Play the whole library", es: "Reproducción aleatoria de toda la biblioteca" },
    Entry { key: "tooltip.search", en: "Search library (Ctrl+F)", es: "Buscar en la biblioteca (Ctrl+F)" },
    Entry { key: "search.placeholder", en: "Search artists, albums, tracks…", es: "Buscar artistas, álbumes, pistas…" },
    Entry { key: "tooltip.queue_toggle", en: "Show/hide queue panel", es: "Mostrar/ocultar la cola" },
    Entry { key: "menu.save_queue", en: "Save queue as playlist…", es: "Guardar la cola como lista de reproducción…" },
    Entry { key: "tooltip.settings", en: "Main Menu", es: "Menú principal" },

    // --- File dialogs ---
    Entry { key: "dialog.choose_folder", en: "Choose a music folder", es: "Elegir una carpeta de música" },
    Entry { key: "dialog.open_playlist", en: "Open playlist", es: "Abrir lista de reproducción" },
    Entry { key: "dialog.save_queue", en: "Save queue", es: "Guardar la cola" },

    // --- Main menu ---
    Entry { key: "menu.folders", en: "Library Folders…", es: "Carpetas de la biblioteca…" },
    Entry { key: "folders.title", en: "Library Folders", es: "Carpetas de la biblioteca" },
    Entry { key: "folders.empty", en: "No folders in the library yet.", es: "Aún no hay carpetas en la biblioteca." },
    Entry { key: "folders.hint", en: "Removing a folder takes it out of the library and forgets which of its tracks were hidden. Nothing on disk is touched, and adding the folder again brings all of it back.", es: "Quitar una carpeta la saca de la biblioteca y olvida qué pistas suyas estaban ocultas. No se toca nada en el disco, y volver a añadir la carpeta lo devuelve todo." },
    Entry { key: "folders.missing", en: "not found on disk", es: "no se encuentra en el disco" },
    Entry { key: "folders.close", en: "Close", es: "Cerrar" },
    Entry { key: "menu.check_tags", en: "Check for missing tags/covers…", es: "Buscar etiquetas/carátulas faltantes…" },
    Entry { key: "menu.shortcuts", en: "Keyboard Shortcuts", es: "Atajos de teclado" },
    Entry { key: "menu.about", en: "About CrateSound", es: "Acerca de CrateSound" },
    Entry { key: "menu.language", en: "Language", es: "Idioma" },
    Entry {
        key: "error.audio_backend",
        en: "CrateSound could not start its audio system.",
        es: "CrateSound no pudo iniciar su sistema de audio.",
    },
    Entry { key: "info.lyrics", en: "Lyrics", es: "Letra" },
    Entry { key: "info.lyrics_source", en: "From a .lrc file next to the track — nothing was fetched online.", es: "Desde un archivo .lrc junto a la pista: no se descargó nada de internet." },
    Entry { key: "tooltip.reveal_playing", en: "Show the playing track in the library", es: "Mostrar la pista en reproducción en la biblioteca" },
    Entry { key: "menu.replaygain", en: "Volume Normalisation (ReplayGain)", es: "Normalización de volumen (ReplayGain)" },
    Entry { key: "menu.sort_by_year", en: "Sort Albums by Year", es: "Ordenar álbumes por año" },
    Entry { key: "menu.clean_names", en: "Tidy Up Display Names", es: "Limpiar nombres mostrados" },
    Entry { key: "menu.close_to_tray", en: "Close to Tray", es: "Cerrar a la bandeja" },
    Entry { key: "tray.unavailable", en: "No system tray is available on this desktop, so closing the window will quit as usual.", es: "No hay bandeja del sistema disponible en este escritorio, así que cerrar la ventana saldrá como de costumbre." },
    Entry { key: "menu.language_note", en: "Takes effect after restart", es: "Se aplicará tras reiniciar" },

    // --- The tray's own menu ---
    //
    // Two of these are things a person cannot do any other way while the window
    // is hidden, which is the test a line has to pass to be in a tray menu at
    // all; the transport three are what every player puts there.
    Entry { key: "tray.show", en: "Show CrateSound", es: "Mostrar CrateSound" },
    Entry { key: "tray.play_pause", en: "Play / Pause", es: "Reproducir / Pausa" },
    Entry { key: "info.read_error", en: "Couldn't read file metadata: {error}", es: "No se pudieron leer los metadatos del archivo: {error}" },
    Entry { key: "filter.m3u", en: "M3U playlists", es: "Listas de reproducción M3U" },
    Entry { key: "tray.quit", en: "Quit", es: "Salir" },

    // --- Tree context menu ---
    Entry { key: "menu.play", en: "Play", es: "Reproducir" },
    Entry { key: "menu.add_to_queue", en: "Add to Queue", es: "Añadir a la cola" },
    Entry { key: "menu.shuffle_play", en: "Shuffle Play", es: "Reproducción aleatoria" },
    Entry { key: "menu.info", en: "Info…", es: "Información…" },
    Entry { key: "menu.remove_from_library", en: "Remove from Library…", es: "Quitar de la biblioteca…" },

    // --- Delete confirmation dialog ---
    Entry { key: "delete.title", en: "Remove from Library", es: "Quitar de la biblioteca" },
    Entry { key: "delete.confirm_one", en: "Remove 1 track from the library?", es: "¿Quitar 1 pista de la biblioteca?" },
    Entry { key: "delete.confirm_many", en: "Remove {n} {track_word} from the library?", es: "¿Quitar {n} {track_word} de la biblioteca?" },
    Entry { key: "delete.dont_ask_again", en: "Don't ask again", es: "No volver a preguntar" },
    Entry { key: "delete.cancel", en: "Cancel", es: "Cancelar" },
    Entry { key: "delete.remove", en: "Remove", es: "Quitar" },

    // --- Playback controls ---
    Entry { key: "tooltip.previous", en: "Previous", es: "Anterior" },
    Entry { key: "tooltip.play", en: "Play", es: "Reproducir" },
    Entry { key: "tooltip.pause", en: "Pause", es: "Pausa" },
    Entry { key: "tooltip.stop", en: "Stop", es: "Detener" },
    Entry { key: "tooltip.next", en: "Next", es: "Siguiente" },
    Entry { key: "tooltip.shuffle", en: "Shuffle", es: "Aleatorio" },
    Entry { key: "tooltip.repeat_off", en: "Repeat: off", es: "Repetir: desactivado" },
    Entry { key: "tooltip.repeat_track", en: "Repeat: track", es: "Repetir: pista" },
    Entry { key: "tooltip.repeat_album", en: "Repeat: album", es: "Repetir: álbum" },
    Entry { key: "tooltip.repeat_all", en: "Repeat: all", es: "Repetir: todo" },
    Entry { key: "tooltip.seek", en: "Seek", es: "Buscar" },
    Entry { key: "tooltip.volume", en: "Volume", es: "Volumen" },

    // --- Queue panel ---
    Entry { key: "queue.title", en: "Queue", es: "Cola" },
    Entry { key: "queue.empty_hint", en: "Drag tracks, albums, or artists here to queue them up.", es: "Arrastra aquí pistas, álbumes o artistas para ponerlos en cola." },
    Entry { key: "queue.clear_tooltip", en: "Clear queue (doesn't stop playback)", es: "Vaciar la cola (no detiene la reproducción)" },
    Entry { key: "queue.remove_tooltip", en: "Remove from queue", es: "Quitar de la cola" },

    // --- Tag fill-in banner ---
    Entry { key: "tagscan.found_one", en: "Found 1 track with incomplete metadata (missing title/artist/album/cover). Complete it from MusicBrainz, Cover Art Archive, iTunes?", es: "Se encontró 1 pista con metadatos incompletos (falta título/artista/álbum/carátula). ¿Completar desde MusicBrainz, Cover Art Archive, iTunes?" },
    Entry { key: "tagscan.found_many", en: "Found {n} {track_word} with incomplete metadata (missing title/artist/album/cover). Complete them from MusicBrainz, Cover Art Archive, iTunes?", es: "Se encontraron {n} {track_word} con metadatos incompletos (falta título/artista/álbum/carátula). ¿Completar desde MusicBrainz, Cover Art Archive, iTunes?" },
    Entry { key: "tagscan.checking", en: "Checking your files for missing tags and covers…", es: "Comprobando tus archivos en busca de etiquetas y carátulas faltantes…" },
    Entry { key: "tagscan.none_found", en: "No missing title/artist/album tags found.", es: "No se encontraron etiquetas de título/artista/álbum faltantes." },
    Entry { key: "tagscan.fill_button", en: "Complete Tags Automatically", es: "Completar etiquetas automáticamente" },
    Entry { key: "tagscan.write_warning", en: "This writes directly into your audio files — the tags/cover become part of the file itself, not a separate record.", es: "Esto se escribe directamente en tus archivos de audio: las etiquetas/carátula pasan a formar parte del propio archivo, no un registro aparte." },
    Entry { key: "writeconfirm.title", en: "Confirm Writing to Files", es: "Confirmar escritura en archivos" },
    Entry { key: "writeconfirm.confirm", en: "Write to Files", es: "Escribir en archivos" },
    Entry { key: "writeconfirm.question_one", en: "Complete tags/cover for 1 track from MusicBrainz, Cover Art Archive, iTunes?", es: "¿Completar etiquetas/carátula de 1 pista desde MusicBrainz, Cover Art Archive, iTunes?" },
    Entry { key: "writeconfirm.question_many", en: "Complete tags/cover for {n} {track_word} from MusicBrainz, Cover Art Archive, iTunes?", es: "¿Completar etiquetas/carátula de {n} {track_word} desde MusicBrainz, Cover Art Archive, iTunes?" },
    Entry { key: "tagscan.dismiss_tooltip", en: "Dismiss", es: "Descartar" },
    Entry { key: "tagscan.progress", en: "Completing tags… ({done}/{total})", es: "Completando etiquetas… ({done}/{total})" },
    Entry { key: "tagscan.done", en: "Tags completed for {done} of {total} {track_word}.", es: "Etiquetas completadas para {done} de {total} {track_word}." },

    // --- Info dialog ---
    Entry { key: "info.title", en: "File Info", es: "Información del archivo" },
    Entry { key: "info.field_title", en: "Title", es: "Título" },
    Entry { key: "info.field_artist", en: "Artist", es: "Artista" },
    Entry { key: "info.field_album", en: "Album", es: "Álbum" },
    Entry { key: "info.field_year", en: "Year", es: "Año" },
    Entry { key: "info.field_genre", en: "Genre", es: "Género" },
    Entry { key: "info.field_duration", en: "Duration", es: "Duración" },
    Entry { key: "info.field_codec", en: "Codec", es: "Códec" },
    Entry { key: "info.field_bitrate", en: "Bitrate", es: "Tasa de bits" },
    Entry { key: "info.field_sample_rate", en: "Sample rate", es: "Frecuencia de muestreo" },
    Entry { key: "info.field_bit_depth", en: "Bit depth", es: "Profundidad de bits" },
    Entry { key: "info.other_metadata", en: "Other metadata", es: "Otros metadatos" },
    Entry { key: "info.missing_tags_note", en: "This file is missing some tags or a cover (title/artist/album/cover).", es: "A este archivo le faltan algunas etiquetas o una carátula (título/artista/álbum/carátula)." },
    Entry { key: "info.fill_tags_button", en: "Complete Tags and Fetch Missing Cover", es: "Completar etiquetas y obtener la carátula faltante" },
    Entry { key: "info.no_cover_embedded", en: "This file has no embedded cover.", es: "Este archivo no tiene una carátula incrustada." },
    Entry { key: "info.search_online_button", en: "Search online for cover/info (MusicBrainz, iTunes)", es: "Buscar carátula/info en línea (MusicBrainz, iTunes)" },
    Entry { key: "info.search_again_button", en: "Search again", es: "Buscar de nuevo" },
    Entry { key: "info.searching", en: "Searching MusicBrainz, Cover Art Archive, iTunes…", es: "Buscando en MusicBrainz, Cover Art Archive, iTunes…" },
    Entry { key: "info.release_date", en: "Release date ({source})", es: "Fecha de lanzamiento ({source})" },
    Entry { key: "info.cover_found", en: "Cover from {source} — not saved to the file.", es: "Carátula de {source}: no guardada en el archivo." },
    Entry { key: "info.no_cover_found_matched", en: "No cover art found, but {source} matched a release.", es: "No se encontró carátula, pero {source} encontró un lanzamiento." },
    Entry { key: "playlist.open_failed", en: "Could not open the playlist: {error}", es: "No se pudo abrir la lista de reproducción: {error}" },
    Entry { key: "playlist.save_failed", en: "Could not save the playlist: {error}", es: "No se pudo guardar la lista de reproducción: {error}" },
    Entry { key: "info.matched_no_details", en: "Matched a release, but it has no further details.", es: "Se encontró un lanzamiento, pero sin más detalles." },
    Entry { key: "info.no_match", en: "No match found: {error}", es: "No se encontraron coincidencias: {error}" },
    Entry { key: "info.internal_error_lookup", en: "Internal error while looking up the release.", es: "Error interno al buscar el lanzamiento." },
    Entry { key: "info.fill_busy", en: "Tags are being completed across the library; try again when that is done.", es: "Se están completando las etiquetas de la biblioteca; inténtelo cuando termine." },
    Entry { key: "info.looking_up", en: "Looking up release info…", es: "Buscando información del lanzamiento…" },
    Entry { key: "info.tags_filled_in", en: "Tags completed.", es: "Etiquetas completadas." },
    Entry { key: "info.write_error", en: "Couldn't write tags: {error}", es: "No se pudieron escribir las etiquetas: {error}" },
    Entry { key: "info.internal_error", en: "Internal error while writing tags.", es: "Error interno al escribir las etiquetas." },
];

#[cfg(test)]
mod tests {
    use super::*;

    /// After "dlya" and "iz" ("for", "of") Russian counts in the genitive.
    /// The Russian is written as its code points; in English, the five say
    /// "Tags completed for 1 of 1 track.", "… for 3 of 5 tracks.", and
    /// "Complete tags/cover for 2 / 21 / 11 tracks from …".
    #[test]
    fn russian_counts_after_a_preposition_are_genitive() {
        let ru = Language::Russian;
        assert_eq!(tag_fill_done(ru, 1, 1), "\u{422}\u{435}\u{433}\u{438} \u{437}\u{430}\u{43f}\u{43e}\u{43b}\u{43d}\u{435}\u{43d}\u{44b} \u{434}\u{43b}\u{44f} 1 \u{438}\u{437} 1 \u{442}\u{440}\u{435}\u{43a}\u{430}.");
        assert_eq!(tag_fill_done(ru, 3, 5), "\u{422}\u{435}\u{433}\u{438} \u{437}\u{430}\u{43f}\u{43e}\u{43b}\u{43d}\u{435}\u{43d}\u{44b} \u{434}\u{43b}\u{44f} 3 \u{438}\u{437} 5 \u{442}\u{440}\u{435}\u{43a}\u{43e}\u{432}.");
        assert_eq!(write_confirm_question(ru, 2), "\u{417}\u{430}\u{43f}\u{43e}\u{43b}\u{43d}\u{438}\u{442}\u{44c} \u{442}\u{435}\u{433}\u{438}/\u{43e}\u{431}\u{43b}\u{43e}\u{436}\u{43a}\u{443} \u{434}\u{43b}\u{44f} 2 \u{442}\u{440}\u{435}\u{43a}\u{43e}\u{432} \u{438}\u{437} MusicBrainz, Cover Art Archive, iTunes?");
        assert_eq!(write_confirm_question(ru, 21), "\u{417}\u{430}\u{43f}\u{43e}\u{43b}\u{43d}\u{438}\u{442}\u{44c} \u{442}\u{435}\u{433}\u{438}/\u{43e}\u{431}\u{43b}\u{43e}\u{436}\u{43a}\u{443} \u{434}\u{43b}\u{44f} 21 \u{442}\u{440}\u{435}\u{43a}\u{430} \u{438}\u{437} MusicBrainz, Cover Art Archive, iTunes?");
        assert_eq!(write_confirm_question(ru, 11), "\u{417}\u{430}\u{43f}\u{43e}\u{43b}\u{43d}\u{438}\u{442}\u{44c} \u{442}\u{435}\u{433}\u{438}/\u{43e}\u{431}\u{43b}\u{43e}\u{436}\u{43a}\u{443} \u{434}\u{43b}\u{44f} 11 \u{442}\u{440}\u{435}\u{43a}\u{43e}\u{432} \u{438}\u{437} MusicBrainz, Cover Art Archive, iTunes?");
        assert_eq!(write_confirm_question(Language::English, 2), "Complete tags/cover for 2 tracks from MusicBrainz, Cover Art Archive, iTunes?");
    }

    #[test]
    fn every_key_resolves_in_every_language() {
        // Catches copy-paste mistakes (a key typo'd differently between
        // rows) that would otherwise silently fall back to showing the
        // raw key string in one specific language only.
        for entry in TABLE {
            for lang in Language::all() {
                let resolved = tr(*lang, entry.key);
                assert_ne!(resolved, entry.key, "key {:?} did not resolve for {:?} (likely a typo in the table)", entry.key, lang);
            }
        }
    }

    #[test]
    fn russian_plural_forms_are_correct() {
        // 1, 21, 101 -> one; 2..4, 22..24 -> few; 5..20, 25..30 -> many
        assert_eq!(russian_plural_form(1, "one", "few", "many"), "one");
        assert_eq!(russian_plural_form(21, "one", "few", "many"), "one");
        assert_eq!(russian_plural_form(101, "one", "few", "many"), "one");
        assert_eq!(russian_plural_form(2, "one", "few", "many"), "few");
        assert_eq!(russian_plural_form(3, "one", "few", "many"), "few");
        assert_eq!(russian_plural_form(24, "one", "few", "many"), "few");
        assert_eq!(russian_plural_form(5, "one", "few", "many"), "many");
        assert_eq!(russian_plural_form(11, "one", "few", "many"), "many");
        assert_eq!(russian_plural_form(12, "one", "few", "many"), "many");
        assert_eq!(russian_plural_form(0, "one", "few", "many"), "many");
    }

    #[test]
    /// "1 artist, 1 track", "2 artists, 3 tracks", "5 artists, 21 tracks",
    /// and "Library is empty", in Russian, written as its code points.
    fn library_subtitle_pluralizes_correctly_in_russian() {
        assert_eq!(library_subtitle(Language::Russian, 1, 1), "1 \u{438}\u{441}\u{43f}\u{43e}\u{43b}\u{43d}\u{438}\u{442}\u{435}\u{43b}\u{44c}, 1 \u{442}\u{440}\u{435}\u{43a}");
        assert_eq!(library_subtitle(Language::Russian, 2, 3), "2 \u{438}\u{441}\u{43f}\u{43e}\u{43b}\u{43d}\u{438}\u{442}\u{435}\u{43b}\u{44f}, 3 \u{442}\u{440}\u{435}\u{43a}\u{430}");
        assert_eq!(library_subtitle(Language::Russian, 5, 21), "5 \u{438}\u{441}\u{43f}\u{43e}\u{43b}\u{43d}\u{438}\u{442}\u{435}\u{43b}\u{435}\u{439}, 21 \u{442}\u{440}\u{435}\u{43a}");
        assert_eq!(library_subtitle(Language::Russian, 0, 0), "\u{411}\u{438}\u{431}\u{43b}\u{438}\u{43e}\u{442}\u{435}\u{43a}\u{430} \u{43f}\u{443}\u{441}\u{442}\u{430}");
    }

    #[test]
    fn library_subtitle_pluralizes_correctly_in_english() {
        assert_eq!(library_subtitle(Language::English, 1, 1), "1 artist, 1 track");
        assert_eq!(library_subtitle(Language::English, 2, 5), "2 artists, 5 tracks");
    }

    /// A language is saved by its name, read back the same, and one the
    /// player does not have is read as English, not as a broken session.
    #[test]
    fn a_saved_language_reads_back_and_a_retired_one_reads_as_english() {
        for lang in Language::all() {
            let saved = serde_json::to_string(lang).unwrap();
            assert_eq!(serde_json::from_str::<Language>(&saved).unwrap(), *lang, "{saved}");
        }
        assert_eq!(serde_json::to_string(&Language::Russian).unwrap(), "\"Russian\"", "the name a session saved by an older version holds");
        for retired in ["\"German\"", "\"French\"", "\"Portuguese\"", "\"Klingon\""] {
            assert_eq!(serde_json::from_str::<Language>(retired).unwrap(), Language::English, "{retired}");
        }
    }
}

#[cfg(test)]
mod table_tests {
    use super::*;

    fn values(entry: &Entry) -> [(&'static str, &'static str); 3] {
        [("en", entry.en), ("ru", russian(entry.key).unwrap_or("")), ("es", entry.es)]
    }

    /// The placeholders in a message are its interface: callers fill
    /// them in with `str::replace`, and a translation that spells one
    /// differently, or drops it, does not fail — it renders the
    /// placeholder text to the user, or silently loses the number the
    /// sentence was about. Nothing else in the build would catch that,
    /// since the table is plain string data.
    #[test]
    fn every_translation_carries_the_same_placeholders_as_the_english() {
        fn placeholders(text: &str) -> Vec<String> {
            let mut found: Vec<String> = Vec::new();
            let mut rest = text;
            while let Some(open) = rest.find('{') {
                let Some(close) = rest[open..].find('}') else { break };
                found.push(rest[open..open + close + 1].to_string());
                rest = &rest[open + close + 1..];
            }
            found.sort();
            found
        }

        for entry in TABLE {
            let expected = placeholders(entry.en);
            for (lang, text) in values(entry) {
                assert_eq!(placeholders(text), expected, "{}: the {lang} text has different placeholders from the English", entry.key);
            }
        }
    }

    /// A blank translation renders as a blank label — a button with no
    /// text on it, in one language only.
    #[test]
    fn no_translation_is_missing() {
        for entry in TABLE {
            for (lang, text) in values(entry) {
                assert!(!text.trim().is_empty(), "{}: the {lang} text is empty", entry.key);
            }
        }
    }

    /// Two entries under one key means the second is unreachable —
    /// `tr` takes the first match — so an edit to it would appear to do
    /// nothing at all.
    #[test]
    fn no_key_appears_twice() {
        let mut seen: Vec<&str> = Vec::new();
        for entry in TABLE {
            assert!(!seen.contains(&entry.key), "{} appears twice; the second one can never be reached", entry.key);
            seen.push(entry.key);
        }
    }

    /// `i18n.ru.txt` is read by key, and the first line with the key wins, so a
    /// second line under one key would be unreachable and a line under a key
    /// the table does not have would never be shown. Every line that is not
    /// a note or blank is one key of the table, once.
    #[test]
    fn every_russian_line_is_one_key_of_the_table() {
        let mut seen: Vec<&str> = Vec::new();
        for line in RUSSIAN.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let Some((key, _)) = line.split_once(" = ") else { panic!("i18n.ru.txt: a line that is not `key = text`: {line}") };
            assert!(TABLE.iter().any(|e| e.key == key), "i18n.ru.txt: {key} is no key of the table");
            assert!(!seen.contains(&key), "i18n.ru.txt: {key} appears twice; the second can never be reached");
            seen.push(key);
        }
        assert_eq!(seen.len(), TABLE.len(), "i18n.ru and the table hold different numbers of keys");
    }

    /// A key with no entry falls back to rendering the key itself —
    /// "menu.folders" on a menu item. `tr` does that deliberately, in
    /// preference to a panic, which makes it worth checking that the
    /// keys really are all there.
    #[test]
    fn a_known_key_never_renders_as_its_own_name() {
        for entry in TABLE {
            for lang in Language::all() {
                assert_ne!(tr(*lang, entry.key), entry.key, "{} rendered as its own key in {lang:?}", entry.key);
            }
        }
    }
}
