//! The audio track that plays when nobody chose one.

/// What the choice reads of one audio track.
pub(super) struct Candidate<'a> {
    pub stream: u32,
    pub playable: bool,
    /// The container says commentary or description for the visually impaired.
    pub side: bool,
    pub name: Option<&'a str>,
    pub language: Option<&'a str>,
    pub default: bool,
}

/// A track that plays, then the film's own sound rather than a commentary or description, then the
/// first of `languages` that a track has, then the container's default, then the first track.
pub(super) fn pick(tracks: &[Candidate], languages: &[String]) -> Option<u32> {
    let wanted: Vec<String> = languages.iter().map(|tag| primary(tag)).collect();
    tracks
        .iter()
        .min_by_key(|track| {
            let language = track.language.map(primary);
            let rank = wanted.iter().position(|tag| Some(tag) == language.as_ref()).unwrap_or(wanted.len());
            (!track.playable, track.side || track.name.is_some_and(names_side_track), rank, !track.default)
        })
        .map(|track| track.stream)
}

/// Many files set no flag on these tracks and only name them.
fn names_side_track(name: &str) -> bool {
    let name = name.to_lowercase().replace('-', " ");
    ["comment", "kommentar", "comentari", "audio descri", "audiodescri", "audiodeskri", "descriptive", "described"]
        .iter()
        .any(|word| name.contains(word))
        // "AD" alone, not the letters inside "Adagio" or "Canada".
        || name.split(|c: char| !c.is_alphanumeric()).any(|word| word == "ad")
}

/// The language of a tag, without its region or script, in one form: `ger`, `deu` and `de-AT` give `de`.
fn primary(tag: &str) -> String {
    let code = tag.split(['-', '_']).next().unwrap_or_default().trim().to_ascii_lowercase();
    match code.as_str() {
        // Both written forms are Norwegian to a listener.
        "nb" | "nn" => "no".into(),
        _ => ISO_639.split(' ').find_map(|pair| pair.strip_prefix(&code).filter(|two| two.len() == 2)).map_or(code, Into::into),
    }
}

/// ISO 639-2 codes, of both the terminology and the bibliographic kind, each followed by its ISO 639-1 code.
const ISO_639: &str = "\
    aaraa abkab aveae afraf akaak amham argan araar asmas avaav aymay azeaz bakba belbe bulbg \
    bisbi bambm benbn bodbo tibbo brebr bosbs catca chece chach cosco crecr cescs czecs chucu \
    chvcv cymcy welcy danda deude gerde divdv dzodz eweee ellel greel engen epoeo spaes estet \
    euseu baqeu fasfa perfa fulff finfi fijfj faofo frafr frefr fryfy glega glagd glggl grngn \
    gujgu glvgv hauha hebhe hinhi hmoho hrvhr hatht hunhu hyehy armhy herhz inaia indid ileie \
    iboig iiiii ipkik idoio islis iceis itait ikuiu jpnja javjv katka geoka konkg kikki kuakj \
    kazkk kalkl khmkm kankn korko kaukr kasks kurku komkv corkw kirky latla ltzlb luglg limli \
    linln laolo litlt lublu lavlv mlgmg mahmh mrimi maomi mkdmk macmk malml monmn marmr msams \
    mayms mltmt myamy burmy nauna ndend nepne ndong nldnl dutnl norno nobno nnono nblnr navnv \
    nyany ocioc ojioj ormom orior ossos panpa plipi polpl pusps porpt quequ rohrm runrn ronro \
    rumro rusru kinrw sansa srdsc sndsd smese sagsg sinsi slksk slosk slvsl smosm snasn somso \
    sqisq albsq srpsr sswss sotst sunsu swesv swasw tamta telte tgktg thath tirti tuktk tgltl \
    filtl tsntn tonto turtr tsots tattt twitw tahty uigug ukruk urdur uzbuz venve vievi volvo \
    wlnwa wolwo xhoxh yidyi yoryo zhaza zhozh chizh cmnzh zulzu";
