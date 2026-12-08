//! Compilación con latexmk: driver y `.latexfrog/latexmkrc` generados, proceso con salida en streaming y cancelación.
//!
//! Esquema de S1 (opción A): el perfil compila `.latexfrog/drivers/lv-<perfil>.tex` con cwd = raíz del proyecto, y su PDF y
//! sus auxiliares quedan en `.latexfrog/build/<perfil>/`. El rc de la app se lee después del `latexmkrc` del proyecto.
//!
//! Detalles que no son obvios:
//! - Los eventos de log llevan **fragmentos de texto**, no líneas: pdflatex escribe `[12] [13] [14]...` sin saltos de
//!   línea durante mucho tiempo y, si sólo se emitieran líneas completas, el panel se vería congelado.
//! - stdout y stderr se leen en hilos separados y por bloques de bytes (no con `lines()`): un byte que no es UTF-8
//!   cortaría la lectura, el pipe se llenaría y latexmk quedaría colgado.
//! - `-max-print-line` va por `-latexoption=`: redefinir `$pdflatex` pisaría los envoltorios del `latexmkrc` del
//!   proyecto (el libro mide cada pasada con `pdflatex_registrado`).
//! - `ok` es "código 0 y existe el PDF". `updated` dice si ese build lo reescribió: un build sin cambios sale con 0
//!   sin tocar el PDF y no es un error.

use crate::error::{Error, Result};
use crate::fsio;
use crate::procs::Job;
use serde::Serialize;
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
/// Sin esto cada pdflatex, biber y makeindex abre una ventana de consola.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum BuildEvent {
    /// Hay un build en curso y este quedó pendiente: corre una sola vez cuando termine (5.6 del plan).
    Queued { #[serde(rename = "profile")] perfil: String },
    /// `retry`: es el reintento después de reparar un `.aux` truncado (el panel no borra el log).
    Started { id: u64, #[serde(rename = "profile")] perfil: String, cmdline: String, retry: bool },
    Log { id: u64, text: String },
    /// Arrancó una regla de latexmk (`Run number N of rule 'X'` del stdout): `tool` es `pdflatex`, `biber`, `makeindex`...; `n`, la vez
    /// que corre esa herramienta en este build (la pasada 2 de `pdflatex`). Es lo que la barra muestra mientras compila.
    Pass { id: u64, n: u32, tool: String },
    /// pgf lanzó la subcompilación de una figura dentro del build (el `-jobname "<cache>/<figura>"` de su línea `Invoking`): `n` es el
    /// orden en este build y `name`, la figura sin carpeta (`C7C9E7-butter-2`).
    Figure { id: u64, n: u32, name: String },
    /// `passes`: pasadas de pdflatex (o del motor) que contó latexmk. `truncated_aux`: el log trae el error de un `.aux`
    /// cortado. `repaired`: este build es el reintento después de borrar los auxiliares.
    Finished {
        id: u64,
        #[serde(rename = "profile")] perfil: String,
        ok: bool,
        code: Option<i32>,
        cancelled: bool,
        ms: u64,
        pdf: Option<String>,
        updated: bool,
        passes: u32,
        truncated_aux: bool,
        repaired: bool,
        /// Lo que encontró el parser del log (`logparse`): el `Builder` los deja en 0 y la sesión los completa.
        errors: u32,
        warnings: u32,
        badboxes: u32,
        /// Las figuras cuya subcompilación lanzó pgf durante el build (`-jobname`); la sesión las verifica. No viaja a la interfaz.
        #[serde(skip)]
        figuras: Vec<String>,
        /// A TeX run ended with a code that is not a plain TeX error (a crash: stack overflow, `127`): latexmk said `gave return code N`.
        /// The session uses it to retry without the precompiled preamble. Does not travel to the interface.
        #[serde(skip)]
        engine_crashed: bool,
        /// Cuánto tardó cada regla de latexmk (`pdflatex`, `biber`, `makeindex`...), en orden, con la hora de su línea `Run number N of rule`
        /// del stdout; es lo que lee el historial. No viaja a la interfaz.
        #[serde(skip)]
        herramientas: Vec<(String, u64)>,
    },
    /// El PDF de un perfil con salida quedó guardado en `file` (relativo a la raíz; puede salir de ella).
    Saved { #[serde(rename = "profile")] perfil: String, file: String },
    /// Algo que no es un build (por ejemplo, el pendiente no se pudo lanzar).
    Error { message: String },
    /// Hay otro trabajo corriendo y la cocción de figuras quedó pendiente.
    BakeQueued,
    /// Arrancó una cocción: se están listando las figuras (una pasada del motor que no dibuja nada).
    BakeListing { id: u64, #[serde(rename = "phase")] fase: String },
    /// Terminó el listado (`listing_ms`): `listed` figuras en total, `total` para cocinar.
    BakeStarted { id: u64, #[serde(rename = "phase")] fase: String, total: u32, listed: u32, listing_ms: u64 },
    /// Una figura terminó (`ok`: salió bien y quedó verificada).
    BakeProgress { id: u64, done: u32, total: u32, name: String, ok: bool },
    /// La cocción terminó. `ceded`: cedió el paso a un build y queda `remaining` por cocinar; `error`: no pudo ni empezar.
    BakeFinished { id: u64, ok: bool, cancelled: bool, ceded: bool, cooked: u32, failed: u32, remaining: u32, ms: u64, error: Option<String> },
    /// Hay otro trabajo corriendo y la exportación quedó pendiente.
    ExportQueued,
    /// Arrancó una exportación de `total` partes (cada una es un build del perfil `export`, con su `Started`/`Log`).
    ExportStarted { id: u64, total: u32 },
    /// Una parte terminó. `num`: el número de capítulo impreso (del `.aux`); `file`: el PDF exportado, relativo a la raíz.
    ExportProgress { id: u64, done: u32, total: u32, part: String, num: Option<String>, file: Option<String>, ok: bool },
    /// La exportación terminó. `dir`: la carpeta de destino, relativa a la raíz.
    ExportFinished { id: u64, ok: bool, cancelled: bool, exported: u32, failed: u32, ms: u64, dir: String, error: Option<String> },
}

pub type Sink = Arc<dyn Fn(BuildEvent) + Send + Sync>;

// --- archivos generados --------------------------------------------------------------------------------------------

/// Caracteres que rompen `\input{"..."}`: se rechazan en lugar de intentar escaparlos.
const PROHIBIDOS_EN_LA_RAIZ: &str = "#%{}\\\"~^$";

fn perfil_valido(p: &str) -> Result<()> {
    if p.is_empty() || !p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(Error::Other(format!("invalid profile name: {p:?} (ASCII, no spaces)")));
    }
    Ok(())
}

pub fn driver_rel(perfil: &str) -> String {
    format!(".latexfrog/drivers/lv-{perfil}.tex")
}

/// El driver completo con que se compiló por última vez el perfil. Con el preámbulo precompilado (`Session::preambulo_precompilado`)
/// `driver_rel` es sólo `% preambulo <huella>` + `\input{…-resto}`, y el driver de verdad (flags, variables, borrador, `\includeonly`)
/// es el que se precompiló, `lv-<perfil>-pre.tex`. Quien quiera saber qué lleva el build tiene que leer éste: leyendo `driver_rel` un
/// PDF en borrador pasaba por publicable.
pub fn driver_completo(root: &Path, perfil: &str) -> Option<String> {
    let t = std::fs::read_to_string(root.join(driver_rel(perfil))).ok()?;
    if t.starts_with("% preambulo ") {
        return std::fs::read_to_string(root.join(format!(".latexfrog/drivers/lv-{perfil}-pre.tex"))).ok();
    }
    Some(t)
}

pub fn pdf_rel(perfil: &str) -> String {
    format!(".latexfrog/build/{perfil}/lv-{perfil}.pdf")
}

/// Qué lleva el driver de un perfil (4.2 del plan).
#[derive(Debug, Clone, Default)]
pub struct DriverSpec {
    pub perfil: String,
    pub root_rel: String,
    /// `\lvParcial{1}`: el perfil no compila el documento entero.
    pub partial: bool,
    /// Macros que se definen vacías antes de cargar la raíz (`\def\CompilacionReducida{}`).
    pub flags: Vec<String>,
    /// The profile's watermark and the profile's visible name (its `{profile}` field).
    pub marca: Option<(crate::config::WatermarkCfg, String)>,
    /// Partes que entran, por `\includeonly`. `None` = no se toca.
    pub includeonly: Option<Vec<String>>,
    /// The parts `\include`d by the document but left out by `includeonly`: their `.aux` is still read (labels and counters keep
    /// the numbers of the whole document), but what it writes to the contents and the lists (`\@writefile`) is dropped, so a
    /// chapter alone does not list the chapters it left out.
    pub excluidas: Vec<String>,
    /// Loader macros whose calls are parts (`ProjectIndex::loader_gates`): with `includeonly`, a call not on the list loads nothing.
    pub cargadores: Vec<(String, crate::graph::Gate)>,
    pub draft_images: bool,
    /// La externalización de figuras que la app agrega en el modo `app` (7 del plan). `None` en el modo `project`: el libro la
    /// trae en su `structure.tex`.
    pub figuras: Option<FigureInject>,
    /// El perfil sólo consume el cache de figuras: `external/mode=graphics if exists`, sin subcompilaciones (spike S5).
    pub solo_cache: bool,
    /// Vista previa de un fragmento (8.2): el documento no lleva ninguna parte y el fragmento entra al principio del cuerpo.
    pub fragmento: bool,
    /// Piezas del documento que el perfil saca (índice, bibliografía, un PDF insertado...).
    pub omitir: Vec<crate::piezas::Pieza>,
    /// Archivos del proyecto que se compilan desde una copia con los bloques de las piezas omitidas comentados: `(original, copia)`,
    /// relativos a la raíz.
    pub sustituciones: Vec<(String, String)>,
    /// Files read from a copy only while one part is read (`piezas::copias_en_partes`): (part, file, copy), relative to the root.
    pub copias_en_partes: Vec<(String, String, String)>,
}

/// Dónde escribe la app el fragmento de la vista previa.
pub const FRAGMENTO_REL: &str = ".latexfrog/fragment/frag.tex";

/// Lo que el modo `app` agrega al driver para externalizar las figuras de un proyecto que no tiene externalización propia.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FigureInject {
    /// La carpeta del cache, relativa a la raíz y con `/`.
    pub dir: String,
    /// El sello (6 hex en mayúsculas): la app lo calcula y lo pasa como macro, así no depende de pdftexcmds ni del motor.
    pub sello: String,
    /// Sólo las `tikzpicture` dentro de `figure` (los del template con `remember picture, overlay` desaparecerían del PDF).
    pub solo_en_figure: bool,
    /// pgf en `mode=list and make`: no cocina, lista (el perfil de cocción).
    pub lista: bool,
    /// Archivo (relativo a la raíz) y slug con el que se nombran sus figuras.
    pub slugs: Vec<(String, String)>,
}

/// A file name that can go inside `\detokenize{...}` and come out as `\CurrentFile` gives it: accents and spaces can (a chapter
/// called `Aproximación de Butterworth`), a brace, a backslash, a comment sign or a parameter sign cannot.
fn nombre_para_clave(t: &str) -> bool {
    !t.is_empty() && t.chars().all(|c| !c.is_control() && !matches!(c, '\\' | '{' | '}' | '%' | '#' | '"'))
}

/// El bloque del modo `app`. Los hooks de LaTeX (`file/before`, `file/after`, `env/figure/begin`, `package/tikz/after`) lo hacen
/// sin tocar el documento del usuario. El nombre de cada figura es `<sello>-<slug>-<n>`: el slug sale del archivo que se está
/// leyendo (con una pila, para que un `\input` dentro de un capítulo no le cambie el nombre al resto del capítulo) y la `n` la
/// lleva pgf, un contador por nombre. Agregar una figura sólo corre los números de las de su archivo.
fn render_figuras(f: &FigureInject) -> Result<Vec<String>> {
    let dir_ok = !f.dir.is_empty()
        && !f.dir.starts_with('/')
        && !f.dir.contains("..")
        && f.dir.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'));
    if !dir_ok {
        return Err(Error::Other(format!("the cache folder {:?} cannot go in the driver (letters, digits, - _ . /)", f.dir)));
    }
    if f.sello.len() != 6 || !f.sello.chars().all(|c| c.is_ascii_digit() || ('A'..='F').contains(&c)) {
        return Err(Error::Other(format!("the stamp {:?} is not 6 uppercase hexadecimal digits", f.sello)));
    }
    let modo = if f.lista { ",mode=list and make" } else { "" };
    let mut l: Vec<String> = vec![
        "% --- cache de figuras (modo app) ---".into(),
        format!("\\def\\lvSello{{{}}}", f.sello),
        "\\def\\lvNombreActual{}".into(),
        "\\newcount\\lvProfundidad".into(),
        "\\def\\lvAplicar{\\ifdefined\\tikzsetfigurename\\ifx\\lvNombreActual\\empty\\else\\expandafter\\tikzsetfigurename\\expandafter{\\lvNombreActual}\\fi\\fi}".into(),
        "\\def\\lvEntrar{\\global\\advance\\lvProfundidad by 1 \\expandafter\\xdef\\csname lvPila@\\the\\lvProfundidad\\endcsname{\\lvNombreActual}\\edef\\lvClave{\\detokenize\\expandafter{\\expanded{\\ifx\\CurrentFilePath\\empty\\else\\CurrentFilePath/\\fi\\CurrentFile}}}\\ifcsname lvslug@\\lvClave\\endcsname\\xdef\\lvNombreActual{\\lvSello-\\csname lvslug@\\lvClave\\endcsname-}\\lvAplicar\\fi}".into(),
        "\\def\\lvSalir{\\xdef\\lvNombreActual{\\csname lvPila@\\the\\lvProfundidad\\endcsname}\\global\\advance\\lvProfundidad by -1 \\lvAplicar}".into(),
        // A figure's own job (pgf defines `\tikzexternalrealjob` for it) ships out no pages but the figure, so a one-shot page
        // background (eso-pic's `\AddToShipoutPictureBG*` on a title page) would land on the figure, outside the group that set it up.
        "\\ifdefined\\tikzexternalrealjob\\AtBeginDocument{\\DisableGenericHook{shipout/background}\\DisableGenericHook{shipout/foreground}}\\fi".into(),
        "\\AddToHook{file/before}{\\lvEntrar}".into(),
        "\\AddToHook{file/after}{\\lvSalir}".into(),
    ];
    let desactivar = if f.solo_en_figure { "\\tikzexternaldisable" } else { "" };
    l.push(format!("\\AddToHook{{package/tikz/after}}{{\\usetikzlibrary{{external}}\\tikzexternalize[prefix={}/{modo}]{desactivar}\\lvAplicar}}", f.dir));
    // circuitikz does `\let\circuitikz\tikzpicture` when it loads, while externalization is off, so its pictures were never
    // externalized. Going through `\tikzpicture` each time, and telling pgf the environment ends with `\end{circuitikz}`, makes
    // them figures like any other. The two definitions are local to the environment's group.
    l.push("\\AddToHook{package/circuitikz/after}{\\def\\circuitikz{\\expandafter\\def\\csname tikzexternal@laTeX@collect@until@end@tikzpicturetikzpicturestring\\endcsname{circuitikz}\\expandafter\\def\\csname tikzexternal@TEXDIALECT@endpicture\\endcsname{\\end{circuitikz}}\\tikzpicture}\\def\\endcircuitikz{\\endtikzpicture}}".into());
    if f.solo_en_figure {
        for e in ["figure", "figure*"] {
            l.push(format!("\\AddToHook{{env/{e}/begin}}{{\\tikzexternalenable}}"));
            l.push(format!("\\AddToHook{{env/{e}/end}}{{\\tikzexternaldisable}}"));
        }
    }
    for (archivo, slug) in &f.slugs {
        if !nombre_para_clave(archivo) || slug.is_empty() || !slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            continue; // such a file's figures go on under the name of the file that brings it in
        }
        // La clave es `\CurrentFilePath/\CurrentFile` (medido con MiKTeX: `\include{Secciones/cap-b}` da `CurrentFile=cap-b.tex` y
        // `CurrentFilePath=Secciones`; un archivo en la raíz, el path vacío). Se agrega también la variante con `./`. Both sides go
        // through `\detokenize`: in pdflatex an accented letter of the driver is an active character, which `\csname` would expand,
        // and `\CurrentFile` holds its bytes as text. Measured with TeX Live 2026: a chapter `Aproximación de Butterworth` gets its
        // own name in pdflatex, xelatex and lualatex; before, its figures took the name of the last file that had one.
        for clave in [archivo.clone(), format!("./{archivo}")] {
            l.push(format!("\\expandafter\\def\\csname lvslug@\\detokenize{{{clave}}}\\endcsname{{{slug}}}"));
        }
    }
    Ok(l)
}

/// Plain text as LaTeX: the characters TeX reads as commands are written as themselves.
fn texto_latex(t: &str) -> String {
    let mut o = String::new();
    for c in t.chars() {
        match c {
            '\\' => o.push_str("\\textbackslash{}"),
            '{' | '}' | '%' | '#' | '$' | '&' | '_' => {
                o.push('\\');
                o.push(c);
            }
            '~' => o.push_str("\\textasciitilde{}"),
            '^' => o.push_str("\\textasciicircum{}"),
            _ => o.push(c),
        }
    }
    o
}

/// `{date}`: the class's `\today`, or the ISO date where the class has none (`minimal`).
const FECHA: &str = "\\ifdefined\\today\\today\\else\\number\\year-\\number\\month-\\number\\day\\fi";

/// The watermark's text: plain text with its fields, `{date}` (the compile's date), `{page}` and `{profile}`.
fn texto_de_marca(t: &str, perfil: &str) -> String {
    let mut o = String::new();
    let mut resto = t;
    while let Some(i) = resto.find('{') {
        o.push_str(&texto_latex(&resto[..i]));
        let r = &resto[i..];
        let campo = [("{date}", FECHA.to_string()), ("{page}", "\\thepage".to_string()), ("{profile}", texto_latex(perfil))].into_iter().find(|(k, _)| r.starts_with(k));
        match campo {
            Some((k, v)) => {
                o.push_str(&v);
                resto = &r[k.len()..];
            }
            None => {
                o.push_str("\\{");
                resto = &r[1..];
            }
        }
    }
    o.push_str(&texto_latex(resto));
    o
}

/// A profile's watermark: drawn under every page's content by the kernel's `shipout/background` hook (a picture with its origin at
/// the page's top left corner), so the document is not touched. xcolor and graphicx are asked for at `\\begin{document}`: a document
/// that loads them already keeps its own options, one that does not gets them without a clash.
fn render_marca(w: &crate::config::WatermarkCfg, perfil: &str) -> Result<Vec<String>> {
    use crate::config::WatermarkPos as P;
    w.validate().map_err(|e| Error::Other(format!("the watermark: {e}")))?;
    let centro = w.position == P::Center;
    let tam = w.size.unwrap_or(if centro { 60.0 } else { 9.0 });
    let angulo = w.angle.unwrap_or(if centro { 45.0 } else { 0.0 });
    // where the text is anchored: x and y as fractions of the paper plus a margin, and the side of the text that sits there
    let (x, y, ancla) = match w.position {
        P::Center => ("0.5\\paperwidth", "-0.5\\paperheight", ""),
        P::Top => ("0.5\\paperwidth", "-1cm", "[t]"),
        P::Bottom => ("0.5\\paperwidth", "-\\paperheight+1cm", "[b]"),
        P::TopLeft => ("1.5cm", "-1cm", "[tl]"),
        P::TopRight => ("\\paperwidth-1.5cm", "-1cm", "[tr]"),
        P::BottomLeft => ("1.5cm", "-\\paperheight+1cm", "[bl]"),
        P::BottomRight => ("\\paperwidth-1.5cm", "-\\paperheight+1cm", "[br]"),
    };
    // drawn at 10pt and scaled: a font without every size (Computer Modern) would put a large one back at 24.88pt
    let serie = if w.bold { "\\bfseries" } else { "" };
    Ok(vec![
        "% --- watermark ---".into(),
        format!("\\AddToHook{{begindocument/before}}{{\\RequirePackage{{xcolor}}\\RequirePackage{{graphicx}}\\definecolor{{lvMarca}}{{HTML}}{{{}}}}}", w.color[1..].to_ascii_uppercase()),
        "\\makeatletter".into(),
        "\\newdimen\\lv@mx \\newdimen\\lv@my".into(),
        format!("\\def\\lv@marca{{{}}}", texto_de_marca(&w.text, perfil)),
        format!(
            "\\AddToHook{{shipout/background}}{{\\setlength\\unitlength{{1pt}}\\lv@mx=\\dimexpr {x}\\relax \\lv@my=\\dimexpr {y}\\relax \\put(\\strip@pt\\lv@mx,\\strip@pt\\lv@my){{\\makebox(0,0){ancla}{{\\rotatebox{{{angulo}}}{{\\scalebox{{{}}}{{\\normalfont\\fontsize{{10}}{{12}}\\selectfont{serie}\\color{{lvMarca!{}!white}}\\lv@marca}}}}}}}}}}",
            tam / 10.0,
            w.opacity
        ),
        "\\makeatother".into(),
    ])
}

/// Lo que va dentro de `{...}` en una macro que genera la app. En lugar de intentar escapar, se rechaza: un valor con
/// llaves, barras o `%` rompería el driver de una forma difícil de ver.
fn texto_seguro(t: &str, que: &str) -> Result<()> {
    if t.is_empty() || t.contains(|c: char| matches!(c, '\\' | '{' | '}' | '%' | '#' | '^' | '~' | '$' | '&' | '\n' | '\r')) {
        return Err(Error::Other(format!("{que} {t:?} cannot go in the driver (no \\ {{ }} % # ^ ~ $ & or line breaks)")));
    }
    Ok(())
}

/// Driver ASCII del perfil: define `\lvPerfil` y `\lvParcial`, los flags y las variables, inyecta `\includeonly` por hook
/// y carga la raíz real del proyecto (4.2 del plan). El nombre del driver es el `\jobname`, así que va sin espacios ni
/// tildes aunque la raíz los tenga (S4). El orden es el de `spikes/s4-driver/gen-driver.mjs`, el que se midió.
/// The driver line that removes `TEXMF_OUTPUT_DIRECTORY` from pgf's figure runs.
/// `\@input` from `\begin{document}` on: the aux of a part left out (`\lv@fuera@<name>.aux`) goes in with `\@writefile` off.
/// It stays for the whole run: the contents and the lists are written when the main aux is read again at `\end{document}`.
/// The macros are defined outside the hook, so no `#` goes through the hook's code.
const LEER_AUX_SIN_LISTAS: &str = r"\makeatletter\def\lv@sin#1{\let\lv@wf\@writefile\let\@writefile\@gobbletwo\lv@input@orig{#1}\let\@writefile\lv@wf}\def\lv@input@leer#1{\ifcsname lv@fuera@\detokenize{#1}\endcsname\expandafter\lv@sin\else\expandafter\lv@input@orig\fi{#1}}\AddToHook{begindocument/before}{\let\lv@input@orig\@input\let\@input\lv@input@leer}\makeatother";

#[cfg(not(windows))]
const SALIDA_DE_PGF: &str = "\\AddToHook{begindocument/before}{\\ifdefined\\tikzexternalize\\tikzset{external/system call/.add={env -u TEXMF_OUTPUT_DIRECTORY }{}}\\fi}";
/// On Windows the shell escape runs through `cmd`, which has no `env`: `set NAME=` there empties the variable for the command
/// after `&`. MiKTeX does not set it, and an empty one changes nothing.
#[cfg(windows)]
const SALIDA_DE_PGF: &str = "\\AddToHook{begindocument/before}{\\ifdefined\\tikzexternalize\\tikzset{external/system call/.add={set TEXMF_OUTPUT_DIRECTORY=& }{}}\\fi}";

/// Live draws a page's pictures by number: the Nth picture is the Nth file the log names with graphicx's `<use FILE>`
/// (`electron/src/draft/draftImages.ts`). pgf loads an externalized figure from the cache with `\saveimageresource` itself and
/// writes nothing, so the numbers moved by one for each figure and the book's figure 9.1 was drawn as a small icon
/// (`coal.png`) loaded after it. Each picture pgf loads is named the same way, with its size, as graphicx names its own.
/// Only Live reads those lines: a profile's build numbers no pictures, so its driver goes without it (`Rol::SoloLive`).
const IMAGENES_DE_PGF_EN_EL_LOG: &str = r"\makeatletter\def\lv@imagenpgf{\lv@definirimagen{\setbox0\hbox{\useimageresource\lastsavedimageresourceindex}\typeout{<use \pgf@filename>^^J(lv) Requested size: \the\wd0\space x \the\ht0.}}}\AddToHook{begindocument/before}{\ifdefined\saveimageresource\ifdefined\pgfsys@defineimage\let\lv@definirimagen\pgfsys@defineimage\let\pgfsys@defineimage\lv@imagenpgf\fi\fi}\makeatother";

/// What a driver line is for. Both drivers come from one list (`driver_lineas`): the profile's driver is every line but the
/// `SoloLive` ones, in order (`render_driver_spec`); Live's places each line by its role (`render_driver_live`), never by reading
/// the text back, so a line added to the profile's driver reaches Live's too.
#[derive(Debug, Clone, PartialEq)]
enum Rol {
    /// The first line, a comment that names the file.
    Cabecera,
    /// Only in Live's driver.
    SoloLive,
    /// `\def\lvPerfil{…}`.
    Perfil,
    /// The comment that heads the pieces left out (`piezas::MARCA_DEL_DRIVER`).
    MarcaDePiezas,
    /// The hook that redefines the pieces left out; it holds what the hook runs.
    Piezas(String),
    /// `\declare@file@substitution{origen}{copia}` on a line of its own; it holds the original.
    Sustitucion(String),
    /// The `\includeonly` hook; it holds the list of parts.
    Includeonly(String),
    /// `\expandafter\def\csname lvParte@…`: a part a loader may load.
    ParteElegida,
    /// The last line: `\input` of the root (or of its copy).
    Carga,
    /// Anything else: the same in both drivers, in the preamble.
    Comun,
}

struct LineaDriver {
    rol: Rol,
    texto: String,
}

/// The driver's lines as they are built; `push` and `extend` add lines of no particular role.
#[derive(Default)]
struct Lineas(Vec<LineaDriver>);

impl Lineas {
    fn con(&mut self, rol: Rol, texto: impl Into<String>) {
        self.0.push(LineaDriver { rol, texto: texto.into() });
    }
    fn push(&mut self, texto: impl Into<String>) {
        self.con(Rol::Comun, texto);
    }
    fn extend(&mut self, textos: impl IntoIterator<Item = String>) {
        for t in textos {
            self.push(t);
        }
    }
}

pub fn render_driver_spec(s: &DriverSpec) -> Result<String> {
    let l: Vec<String> = driver_lineas(s)?.into_iter().filter(|l| l.rol != Rol::SoloLive).map(|l| l.texto).collect();
    Ok(l.join("\n") + "\n")
}

/// How Live's driver reads the file that opens the document (`Session::live_driver` writes the copies).
pub struct CargaLive<'a> {
    /// The project file that has `\begin{document}`, relative to the root.
    pub origen: &'a str,
    /// The copy of what comes before `\begin{document}` in it, with `.tex`.
    pub pre: &'a str,
    /// The copy of what follows it, with `.tex`.
    pub resto: &'a str,
    /// The preamble reads `\lvPerfil`: it stays before `\begin{document}`.
    pub lee_perfil: bool,
}

/// Live's driver for the same spec as the profile's driver: the same lines, with the document's `\begin{document}` in the file
/// itself, as Live needs to keep the preamble warm (`Session::live_driver`). What only names the profile or its parts goes after
/// `\begin{document}`, so it is not part of the preamble Live keeps warm: `\lvPerfil` (unless the preamble reads it), the parts
/// (`\includeonly` from a copy taken in the preamble: it only sets the list `\include` reads), the parts a loader may load, and
/// the pieces left out. Those are commands redefined at `begindocument/before`; redefined right after `\begin{document}` instead
/// they do the same (nothing prints between the two), and two profiles that leave out different pieces keep one preamble: on the
/// book, four profiles named two preambles, so a switch between them started the warm lualatex again.
pub fn render_driver_live(s: &DriverSpec, c: &CargaLive) -> Result<String> {
    let mut pre = Vec::new();
    let mut cuerpo = Vec::new();
    for LineaDriver { rol, texto } in driver_lineas(s)? {
        match rol {
            Rol::Cabecera => pre.push("% Live driver (generated by Latex Frog, do not edit)".to_string()),
            Rol::Perfil if c.lee_perfil => pre.push(texto),
            Rol::Perfil | Rol::ParteElegida => cuerpo.push(texto),
            Rol::MarcaDePiezas => {}
            Rol::Piezas(redefiniciones) => cuerpo.push(redefiniciones),
            Rol::Includeonly(partes) => cuerpo.push(format!("\\lvIncludeonly{{{partes}}}")),
            // the file that opens the document is read from the copy that stops before it
            Rol::Sustitucion(origen) if origen == c.origen => {}
            Rol::Carga if c.origen == s.root_rel => pre.push(format!("\\input{{{}}}", c.pre.trim_end_matches(".tex"))),
            Rol::Carga => {
                pre.push(format!("\\makeatletter\\declare@file@substitution{{{}}}{{{}}}\\makeatother", c.origen, c.pre));
                pre.push(texto);
            }
            Rol::SoloLive | Rol::Sustitucion(_) | Rol::Comun => pre.push(texto),
        }
    }
    pre.push("\\begin{document}".into());
    pre.extend(cuerpo);
    pre.push(format!("\\input{{{}}}", c.resto.trim_end_matches(".tex")));
    Ok(pre.join("\n") + "\n")
}

fn driver_lineas(s: &DriverSpec) -> Result<Vec<LineaDriver>> {
    let perfil = &s.perfil;
    perfil_valido(perfil)?;
    if let Some(c) = s.root_rel.chars().find(|c| PROHIBIDOS_EN_LA_RAIZ.contains(*c)) {
        return Err(Error::InvalidPath(format!("{:?}: the character {c:?} breaks \\input", s.root_rel)));
    }
    let mut l = Lineas::default();
    l.con(Rol::Cabecera, format!("% {} (generado por Latex Frog, no editar)", driver_rel(perfil)));
    // taken before the root loads, in every profile (with or without parts), so the line is the same in all of them
    l.con(Rol::SoloLive, "\\let\\lvIncludeonly\\includeonly");
    l.con(Rol::SoloLive, IMAGENES_DE_PGF_EN_EL_LOG);
    l.con(Rol::Perfil, format!("\\def\\lvPerfil{{{perfil}}}"));
    l.push(format!("\\def\\lvParcial{{{}}}", if s.partial { 1 } else { 0 }));
    // Las imágenes como cajas del tamaño que tendrían, sin incluir el archivo. Es lo que hace el «Fast [draft]» de Overleaf (su
    // `DraftModeManager` antepone estas dos líneas al archivo principal): `graphics` además de `graphicx`, por si el documento carga
    // uno u otro.
    if s.draft_images {
        l.push("\\PassOptionsToPackage{draft}{graphicx}");
        l.push("\\PassOptionsToPackage{draft}{graphics}");
    }
    for f in &s.flags {
        if !crate::config::macro_valida(f) {
            return Err(Error::Other(format!("{f:?} cannot be a macro name")));
        }
        l.push(format!("\\def\\{f}{{}}"));
    }
    if let Some((w, visible)) = &s.marca {
        l.extend(render_marca(w, visible)?);
    }
    if let Some(f) = &s.figuras {
        l.extend(render_figuras(f)?);
    }
    // TeX Live hands the build's `-output-directory` to the pdflatex runs pgf starts, through `TEXMF_OUTPUT_DIRECTORY`: the figure
    // would be written to `.latexfrog/build/<profile>/<cache>` instead of the cache at the root.
    l.push(SALIDA_DE_PGF);
    if let Some(redefiniciones) = crate::piezas::redefiniciones_del_driver(&s.omitir) {
        l.con(Rol::MarcaDePiezas, crate::piezas::MARCA_DEL_DRIVER);
        l.con(Rol::Piezas(redefiniciones.clone()), format!("\\AddToHook{{begindocument/before}}{{{redefiniciones}}}"));
    }
    // Los archivos con piezas sacadas se leen desde su copia (`\declare@file@substitution`, núcleo de LaTeX 2020-10): el proyecto no se
    // toca. La raíz no pasa por `\input` con su nombre, así que si es ella la que tiene la copia se carga la copia directamente.
    let mut raiz = s.root_rel.clone();
    let otras: Vec<&(String, String)> = s.sustituciones.iter().filter(|(o, c)| if *o == s.root_rel { raiz = c.clone(); false } else { true }).collect();
    if !otras.is_empty() {
        l.push("\\makeatletter");
        for (o, c) in otras {
            if let Some(ch) = o.chars().chain(c.chars()).find(|ch| PROHIBIDOS_EN_LA_RAIZ.contains(*ch)) {
                return Err(Error::InvalidPath(format!("{o:?}: the character {ch:?} cannot be substituted")));
            }
            l.con(Rol::Sustitucion(o.clone()), format!("\\declare@file@substitution{{{o}}}{{{c}}}"));
        }
        l.push("\\makeatother");
    }
    if s.solo_cache {
        // Va por hook y no en el preámbulo: la raíz (o el bloque `app`) llama a `\tikzexternalize` con su propio modo, y el hook
        // corre después, justo antes de `\begin{document}`.
        l.push("\\AddToHook{begindocument/before}{\\tikzset{external/mode=graphics if exists}}");
    }
    if let Some(partes) = &s.includeonly {
        for p in partes {
            texto_seguro(p, "the part")?;
            if p.contains(',') {
                return Err(Error::Other(format!("the part {p:?} has a comma: it cannot be named in \\includeonly")));
            }
        }
        // `\includeonly` sólo vale en el preámbulo. El hook corre al principio de `\begin{document}`, antes de que LaTeX
        // lo prohíba, y así no hay que editar la raíz del usuario (S4: el PDF sale idéntico píxel a píxel).
        l.con(Rol::Includeonly(partes.join(",")), format!("\\AddToHook{{begindocument/before}}{{\\includeonly{{{}}}}}", partes.join(",")));
        // The aux of a part left out is read at \begin{document} (from the main aux's `\@input`): read it without its lines for
        // the contents, the lists of figures and tables. Names compared detokenized, so accents and spaces are safe.
        let fuera: Vec<&String> = s.excluidas.iter().filter(|p| !partes.contains(p) && texto_seguro(p, "the part").is_ok()).collect();
        if !fuera.is_empty() {
            for p in fuera {
                l.push(format!("\\expandafter\\def\\csname lv@fuera@\\detokenize{{{p}.aux}}\\endcsname{{}}"));
            }
            l.push(LEER_AUX_SIN_LISTAS);
        }
        // A part a loader `\input`s is out of `\includeonly`'s reach: the macro is wrapped, once the preamble has defined it, so
        // a call whose name is not chosen loads nothing. It still runs, into a box that is thrown away and with `\input` off, so
        // its counters step and a chosen exercise keeps the number it has in the whole document (as `\include` keeps a chapter's).
        if !s.cargadores.is_empty() {
            for p in partes {
                l.con(Rol::ParteElegida, format!("\\expandafter\\def\\csname lvParte@{p}\\endcsname{{}}"));
            }
        }
        for (cmd, g) in &s.cargadores {
            if !cmd.bytes().all(|c| c.is_ascii_alphabetic()) || g.arg >= g.arity || g.arity > 9 {
                continue;
            }
            let args: String = (1..=g.arity).map(|i| format!("{{#{i}}}")).collect();
            l.push(format!(
                "\\AddToHook{{begindocument/before}}{{\\ifdefined\\lvCarga{cmd}\\else\\NewCommandCopy\\lvCarga{cmd}\\{cmd}\\renewcommand\\{cmd}[{n}]{{\\ifcsname lvParte@#{k}\\endcsname\\lvCarga{cmd}{args}\\else\\begingroup\\setbox0\\vbox{{\\def\\input##1{{}}\\lvCarga{cmd}{args}}}\\endgroup\\fi}}\\fi}}",
                n = g.arity,
                k = g.arg + 1
            ));
        }
    }
    // A part's files with pieces left out (a guide's cover, a heading left empty) are read from a copy with those lines commented
    // (`piezas::copias_en_partes`). The kernel's substitution knows a file by its name alone, and the root and every guide are
    // `main.tex`, so a copy is declared only while its part is read: the loaders that read parts are wrapped to say which part
    // that is (`\lvParteActual`, a stack for an exercise inside its guide), declaring its copies on entering it and taking them
    // back on leaving it. These wrappers go after the gates above, so a part left out still steps its counters as before.
    let mut por_parte: Vec<(&str, Vec<(String, &str)>)> = Vec::new();
    for (parte, rel, copia) in &s.copias_en_partes {
        texto_seguro(parte, "the part")?;
        let nombre = rel.rsplit('/').next().unwrap_or(rel);
        if let Some(ch) = nombre.chars().chain(copia.chars()).find(|ch| PROHIBIDOS_EN_LA_RAIZ.contains(*ch)) {
            return Err(Error::InvalidPath(format!("{rel:?}: the character {ch:?} cannot be substituted")));
        }
        let nombre = if nombre.contains('.') { nombre.to_string() } else { format!("{nombre}.tex") };
        match por_parte.iter_mut().find(|(p, _)| p == parte) {
            Some((_, v)) => v.push((nombre, copia)),
            None => por_parte.push((parte, vec![(nombre, copia)])),
        }
    }
    if !por_parte.is_empty() && !s.cargadores.is_empty() {
        // the stack ends in `\lvBase`: what is left after a pop is never one braced group alone, which TeX would unbrace
        l.push("\\let\\lvBase\\relax\\def\\lvParteActual{}\\def\\lvPila{\\lvBase}");
        l.push("\\def\\lvEntra#1{\\xdef\\lvPila{{\\lvParteActual}\\lvPila}\\xdef\\lvParteActual{#1}\\ifcsname lvCopias@#1\\endcsname\\csname lvCopias@#1\\endcsname\\fi}");
        l.push("\\def\\lvSale{\\ifcsname lvSinCopias@\\lvParteActual\\endcsname\\csname lvSinCopias@\\lvParteActual\\endcsname\\fi\\expandafter\\lvSaleDe\\lvPila\\lvFin}");
        l.push("\\def\\lvSaleDe#1#2\\lvFin{\\xdef\\lvParteActual{#1}\\xdef\\lvPila{#2}}");
        l.push("\\makeatletter");
        for (parte, copias) in &por_parte {
            let pon: String = copias.iter().map(|(n, c)| format!("\\declare@file@substitution{{{n}}}{{{c}}}")).collect();
            let quita: String = copias.iter().map(|(n, _)| format!("\\undeclare@file@substitution{{{n}}}")).collect();
            l.push(format!("\\expandafter\\def\\csname lvCopias@{parte}\\endcsname{{{pon}}}"));
            l.push(format!("\\expandafter\\def\\csname lvSinCopias@{parte}\\endcsname{{{quita}}}"));
        }
        l.push("\\makeatother");
        for (cmd, g) in &s.cargadores {
            if !cmd.bytes().all(|c| c.is_ascii_alphabetic()) || g.arg >= g.arity || g.arity > 9 {
                continue;
            }
            let args: String = (1..=g.arity).map(|i| format!("{{#{i}}}")).collect();
            l.push(format!(
                "\\AddToHook{{begindocument/before}}{{\\ifdefined\\lvMarca{cmd}\\else\\NewCommandCopy\\lvMarca{cmd}\\{cmd}\\renewcommand\\{cmd}[{n}]{{\\lvEntra{{#{k}}}\\lvMarca{cmd}{args}\\lvSale}}\\fi}}",
                n = g.arity,
                k = g.arg + 1
            ));
        }
    }
    if s.fragmento {
        // `begindocument/end` corre al terminar `\begin{document}`: el fragmento es lo primero del cuerpo. Con `\includeonly{}` ninguna
        // parte entra, así que el PDF es sólo el fragmento (más lo que la raíz imprima fuera de las partes).
        l.push("\\AddToHook{begindocument/end}{\\input{.latexfrog/fragment/frag}}");
    }
    let base = raiz.strip_suffix(".tex").or_else(|| raiz.strip_suffix(".TEX")).unwrap_or(&raiz);
    l.con(Rol::Carga, format!("\\input{{\"{base}\"}}"));
    Ok(l.0)
}

/// El driver del perfil sin flags ni partes: el del completo de F1.
pub fn render_driver(perfil: &str, root_rel: &str) -> Result<String> {
    render_driver_spec(&DriverSpec { perfil: perfil.into(), root_rel: root_rel.into(), ..Default::default() })
}

/// `.latexfrog/latexmkrc`: auxiliares y PDF por perfil (S1, opción A). Se lee después del del proyecto, que en el libro
/// pone `$out_dir = '../PDF'`. Con el perfil en `LV_PERFIL` un solo rc sirve para todos.
///
/// Dos variables de entorno, las dos por lo mismo (cada una la descubrió una prueba distinta):
/// - `TEXINPUTS` con `.latexfrog/drivers`: la subcompilación de pgf hace `\input{<driver>}` desde la raíz y sin esto no lo
///   encuentra (S1).
/// - `INDEXSTYLE` con la raíz: **latexmk corre makeindex desde el directorio de salida**, con nombres sueltos
///   (`makeindex -s StyleInd.ist -o "lv-completo.ind" "lv-completo.idx"`). El `$makeindex` del libro nombra su estilo
///   relativo a la raíz, y sin esto falla con "Index style file StyleInd.ist not found" y el build sale con 12
///   (F1, paso 0: es el perfil que S1 no había probado, porque ni el parcial ni el rápido llevan índice).
pub fn render_latexmkrc() -> String {
    [
        "# Latex Frog: auxiliares y PDF por perfil. Se lee DESPUÉS del latexmkrc del proyecto.",
        "use Cwd;",
        "my $p = $ENV{LV_PERFIL} or die 'falta LV_PERFIL';",
        "my $sep = ($^O eq 'MSWin32') ? ';' : ':';",
        "$out_dir = \".latexfrog/build/$p\";",
        "$aux_dir = \".latexfrog/build/$p\";",
        "$emulate_aux = 0;",
        // A project's `$do_cd = 1` would run TeX in the driver's folder (`.latexfrog/drivers`), where the document is not found.
        "$do_cd = 0;",
        "$ENV{TEXINPUTS} = \".latexfrog/drivers$sep\" . ($ENV{TEXINPUTS} // '');",
        "$ENV{INDEXSTYLE} = getcwd() . ($ENV{INDEXSTYLE} ? $sep . $ENV{INDEXSTYLE} : '');",
        // bibtex runs inside the build folder: `\bibliography{refs}` and a project `.bst` are found from the project's top
        "$ENV{BIBINPUTS} = getcwd() . $sep . ($ENV{BIBINPUTS} // '');",
        "$ENV{BSTINPUTS} = getcwd() . $sep . ($ENV{BSTINPUTS} // '');",
        // MiKTeX creates the folders of `\\include{Cap/x}` aux files in the output directory; TeX Live does not and the build stops with
        // "I can't write on file": the project's folders (hidden ones left out) are repeated inside the output directory. Not on
        // Windows, where this walk takes 0.3 s on the book: there the session creates the parts' folders itself before each build
        // (`auxiliares::ensure_include_dirs`), which every build of the app goes through.
        "if ($^O ne 'MSWin32') { require File::Find; require File::Path; File::Find::find({ no_chdir => 1, wanted => sub { if (-d $_ && $_ ne '.') { if (m{/\\.}) { $File::Find::prune = 1; return; } File::Path::make_path(\"$out_dir/\" . substr($_, 2)); } } }, '.'); }",
        "",
    ]
    .join("\n")
}

/// The rc that asks latexmk for the search paths the project's `latexmkrc` sets, and stops. Values go out in hex: latexmk switches
/// the Windows console to the ANSI code page, and a path with `á` would not survive it.
const RC_ENTORNO: &str = "foreach my $k (sort keys %ENV) { next unless $k =~ /(INPUTS|FONTS)$/; print STDOUT \"LVENV \", $k, \" \", unpack('H*', $ENV{$k}), \"\\n\"; }\nexit 0;\n";

/// The search paths (`TEXINPUTS`, `BIBINPUTS`, `TTFONTS`, ...) the project's `latexmkrc` leaves in the environment, for the TeX runs
/// that do not go through latexmk (the figure bake). A project that finds its class through `ensure_path('TEXINPUTS', 'style//')`
/// does not compile without them. Empty without a `latexmkrc`; asked once per version of the rc (latexmk takes ~0.5 s to start).
pub fn entorno_del_latexmkrc(root: &Path) -> Vec<(String, String)> {
    type Cache = std::collections::HashMap<std::path::PathBuf, ((SystemTime, u64), Vec<(String, String)>)>;
    static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
    let Some(rc) = ["latexmkrc", ".latexmkrc"].iter().map(|n| root.join(n)).find(|p| p.is_file()) else {
        return vec![];
    };
    let Ok(meta) = std::fs::metadata(&rc) else { return vec![] };
    let clave = (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len());
    if let Some((c, v)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).get(root) {
        if *c == clave {
            return v.clone();
        }
    }
    let consulta = root.join(".latexfrog").join("lv-entorno.rc");
    if write_if_changed(&consulta, RC_ENTORNO).is_err() {
        return vec![];
    }
    let programa = std::env::var_os("LV_LATEXMK").unwrap_or_else(|| "latexmk".into());
    let mut cmd = Command::new(programa);
    cmd.args(["-r", ".latexfrog/lv-entorno.rc"]).current_dir(root).stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let v = match cmd.output() {
        Ok(salida) => parsear_entorno(&String::from_utf8_lossy(&salida.stdout)),
        Err(_) => return vec![],
    };
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(root.to_path_buf(), (clave, v.clone()));
    v
}

/// `LVENV <name> <hex>` lines. Bytes that are not UTF-8 are read as Latin-1, which is what the ANSI code page gives for `á`.
fn parsear_entorno(salida: &str) -> Vec<(String, String)> {
    salida
        .lines()
        .filter_map(|l| {
            let mut p = l.trim_end().strip_prefix("LVENV ")?.splitn(2, ' ');
            let (k, hex) = (p.next()?, p.next().unwrap_or(""));
            let bytes = (0..hex.len() / 2).map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()).collect::<Option<Vec<u8>>>()?;
            let v = String::from_utf8(bytes.clone()).unwrap_or_else(|_| bytes.iter().map(|&b| b as char).collect());
            Some((k.to_string(), v))
        })
        .collect()
}

/// Escribe sólo si cambió: tocar el mtime de un archivo que latexmk lee lo hace recompilar.
pub fn write_if_changed(path: &Path, text: &str) -> Result<bool> {
    if std::fs::read(path).is_ok_and(|b| b == text.as_bytes()) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::Io(format!("{}: {e}", dir.display())))?;
    }
    std::fs::write(path, text).map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
    Ok(true)
}

/// `-shell-escape` sólo si el perfil externaliza figuras (5.1 del plan).
pub fn latexmk_args_for(perfil: &str, engine: &str, shell_escape: bool) -> Result<Vec<String>> {
    let motor = match engine {
        "pdflatex" => "-pdf",
        "xelatex" => "-xelatex",
        "lualatex" => "-lualatex",
        otro => return Err(Error::Other(format!("motor desconocido: {otro:?}"))),
    };
    Ok([motor]
        .into_iter()
        .chain(shell_escape.then_some("-shell-escape"))
        .chain(["-synctex=1", "-interaction=nonstopmode", "-file-line-error"])
        // MiKTeX's lualatex stops on `-max-print-line` ("unrecognized option") before writing a log, and has no other way to
        // widen it: its log wraps at 79 columns.
        .chain((engine != "lualatex").then_some("-latexoption=-max-print-line=10000"))
        .chain(["-r", ".latexfrog/latexmkrc"])
        .map(String::from)
        .chain([driver_rel(perfil)])
        .collect())
}

pub fn latexmk_args(perfil: &str) -> Vec<String> {
    latexmk_args_for(perfil, "pdflatex", false).expect("pdflatex es un motor válido")
}

/// Todo lo que el `Builder` necesita saber de un build, ya resuelto por quien lo pide.
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub perfil: String,
    pub root_rel: String,
    /// Texto del driver (`render_driver_spec`).
    pub driver: String,
    pub engine: String,
    pub shell_escape: bool,
    /// Es el reintento después de reparar un `.aux` truncado.
    pub retry: bool,
    /// Una sola pasada y sin biber (la vista previa de un fragmento): las referencias y las citas salen de lo que dejaron las
    /// compilaciones anteriores. Medido en el libro: 3 o 4 pasadas de 1,5 s más biber (6,6 a 8,4 s) por un párrafo.
    pub una_pasada: bool,
    /// El formato con el preámbulo precompilado (`formato.rs`), relativo a la raíz y sin `.fmt`: va a pdflatex como `-fmt=`.
    pub formato: Option<String>,
}

impl RunSpec {
    /// El perfil de F1: sin flags ni partes, con pdflatex.
    pub fn simple(perfil: &str, root_rel: &str) -> Result<RunSpec> {
        Ok(RunSpec {
            perfil: perfil.into(),
            root_rel: root_rel.into(),
            driver: render_driver(perfil, root_rel)?,
            engine: "pdflatex".into(),
            shell_escape: false,
            retry: false,
            una_pasada: false,
            formato: None,
        })
    }
}

/// Cuenta pasadas y busca el error de un `.aux` truncado mientras pasa la salida de latexmk, sin guardarla entera (el
/// log del libro completo pesa megas). Las agujas pueden quedar partidas entre dos fragmentos: se conserva la cola del
/// anterior y sólo se cuentan las coincidencias que terminan en el fragmento nuevo, para no contar dos veces.
#[derive(Default)]
pub(crate) struct Contador {
    cola: String,
    /// La línea que todavía no terminó, para leer las `Invoking ... -jobname "<cache>/<figura>"` de pgf aunque lleguen
    /// partidas entre dos fragmentos.
    linea: String,
    pub pasadas: u32,
    pub truncado: bool,
    /// latexmk dijo `gave return code N` con un N que no es el 0 ni el 1 de un error común de TeX: el motor se cayó.
    pub motor_caido: bool,
    /// Las figuras cuya subcompilación lanzó pgf (el `-jobname` con el que se lanzó), en orden y sin repetir.
    pub figuras: Vec<String>,
    /// Cuándo arrancó cada regla de latexmk (`Run number N of rule 'X'`): sirve para saber cuánto tardó cada pasada.
    marcas: Vec<(String, Instant)>,
    /// Lo que se vio desde la última vez que se pidió (`tomar_novedades`): el lector del stream lo avisa a la interfaz.
    novedades: Vec<Novedad>,
}

/// Algo que ocurrió en el build y la barra quiere saber mientras pasa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Novedad {
    /// Arrancó una regla de latexmk; `n` es la vez de esa herramienta (la 2.ª de `pdflatex`).
    Regla { n: u32, regla: String },
    /// pgf lanzó la subcompilación de una figura (la `n`-ésima de este build).
    Figura { n: u32, nombre: String },
}

/// La regla de una línea `Run number 2 of rule 'pdflatex'`.
fn regla_de(linea: &str) -> Option<&str> {
    let i = linea.find("Run number ")?;
    let r = linea[i..].find("of rule '")? + i + "of rule '".len();
    let fin = linea[r..].find('\'')?;
    let n = &linea[r..r + fin];
    (!n.is_empty()).then_some(n)
}

/// El N de `Command for 'pdflatex' gave return code N`.
fn codigo_de_retorno(linea: &str) -> Option<i64> {
    let i = linea.find("gave return code ")? + "gave return code ".len();
    let digitos: String = linea[i..].trim_start().chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
    digitos.parse().ok()
}

/// Lo que sigue a `-jobname "` hasta la comilla de cierre, si hay.
fn jobname_de(linea: &str) -> Option<&str> {
    let i = linea.find("-jobname \"")? + "-jobname \"".len();
    let fin = linea[i..].find('"')?;
    let n = &linea[i..i + fin];
    (!n.is_empty()).then_some(n)
}

const AGUJAS_PASADA: [&str; 3] = ["of rule 'pdflatex'", "of rule 'xelatex'", "of rule 'lualatex'"];
/// El error que documenta el libro (`\@newl@bel`) y su variante del `.out` de bookmark (`\BKM@entry`).
const AGUJAS_TRUNCADO: [&str; 2] = ["File ended while scanning use of \\@newl@bel", "File ended while scanning use of \\BKM@entry"];
const LARGO_DE_COLA: usize = 64;

impl Contador {
    /// Lo que tardó cada regla: de su línea `Run number` a la de la siguiente, y la última hasta `fin`.
    pub(crate) fn herramientas(&self, fin: Instant) -> Vec<(String, u64)> {
        self.marcas
            .iter()
            .enumerate()
            .map(|(i, (regla, t))| {
                let hasta = self.marcas.get(i + 1).map_or(fin, |m| m.1);
                (regla.clone(), hasta.saturating_duration_since(*t).as_millis() as u64)
            })
            .collect()
    }

    /// Lo que se vio desde la última vez (reglas que arrancaron y figuras que pgf lanzó), en orden.
    pub(crate) fn tomar_novedades(&mut self) -> Vec<Novedad> {
        std::mem::take(&mut self.novedades)
    }

    pub(crate) fn push(&mut self, s: &str) {
        let previo = self.cola.len();
        let ventana = format!("{}{}", self.cola, s);
        let nuevas = |aguja: &str| ventana.match_indices(aguja).filter(|(i, _)| i + aguja.len() > previo).count();
        self.pasadas += AGUJAS_PASADA.iter().map(|a| nuevas(a) as u32).sum::<u32>();
        if AGUJAS_TRUNCADO.iter().any(|a| nuevas(a) > 0) {
            self.truncado = true;
        }
        let desde = ventana.char_indices().rev().nth(LARGO_DE_COLA - 1).map(|(i, _)| i).unwrap_or(0);
        self.cola = ventana[desde..].to_string();

        // Las figuras que pgf lanza: una línea por figura. pdflatex escribe `[12] [13]` sin saltos, así que lo que no
        // termina en salto se acota para no crecer sin límite.
        self.linea.push_str(s);
        while let Some(i) = self.linea.find('\n') {
            if let Some(codigo) = codigo_de_retorno(&self.linea[..i]) {
                if codigo != 0 && codigo != 1 {
                    self.motor_caido = true;
                }
            }
            if let Some(regla) = regla_de(&self.linea[..i]) {
                self.marcas.push((regla.to_string(), Instant::now()));
                let n = self.marcas.iter().filter(|(r, _)| r == regla).count() as u32;
                self.novedades.push(Novedad::Regla { n, regla: regla.to_string() });
            }
            if let Some(n) = jobname_de(&self.linea[..i]) {
                if !self.figuras.iter().any(|f| f == n) {
                    self.figuras.push(n.to_string());
                    self.novedades.push(Novedad::Figura { n: self.figuras.len() as u32, nombre: n.to_string() });
                }
            }
            self.linea.drain(..=i);
        }
        if self.linea.len() > 8192 {
            let corte = self.linea.char_indices().rev().nth(4095).map(|(i, _)| i).unwrap_or(0);
            self.linea.drain(..corte);
        }
    }
}

// --- salida en streaming --------------------------------------------------------------------------------------------

/// Decodifica UTF-8 por bloques sin partir un carácter: lo que quede incompleto al final del bloque espera al
/// siguiente. Los bytes inválidos se reemplazan por U+FFFD, como `from_utf8_lossy`.
#[derive(Default)]
pub(crate) struct Utf8Chunker {
    pendiente: Vec<u8>,
}

impl Utf8Chunker {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        self.pendiente.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pendiente) {
                Ok(s) => {
                    out.push_str(s);
                    self.pendiente.clear();
                    return out;
                }
                Err(e) => {
                    let v = e.valid_up_to();
                    out.push_str(std::str::from_utf8(&self.pendiente[..v]).unwrap_or(""));
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{FFFD}');
                            self.pendiente.drain(..v + n);
                        }
                        None => {
                            // Secuencia cortada al final del bloque: se espera el resto.
                            self.pendiente.drain(..v);
                            return out;
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn finish(&mut self) -> String {
        if self.pendiente.is_empty() {
            String::new()
        } else {
            self.pendiente.clear();
            "\u{FFFD}".into()
        }
    }
}

fn leer_flujo<R: Read>(mut r: R, tx: mpsc::Sender<String>) {
    let mut chunker = Utf8Chunker::default();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let s = chunker.push(&buf[..n]);
                if !s.is_empty() && tx.send(s).is_err() {
                    return;
                }
            }
        }
    }
    let resto = chunker.finish();
    if !resto.is_empty() {
        let _ = tx.send(resto);
    }
}

// --- el builder ------------------------------------------------------------------------------------------------------

struct Activo {
    pid: u32,
    cancelado: Arc<AtomicBool>,
    job: Option<Arc<Job>>,
}

pub struct Builder {
    estado: Arc<Mutex<Option<Activo>>>,
    siguiente: AtomicU64,
    programa: OsString,
    /// Argumentos que van antes de los de latexmk: sólo los usan los tests, para correr un script en su lugar.
    pre_args: Vec<OsString>,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    pub fn new() -> Self {
        let programa = std::env::var_os("LV_LATEXMK").unwrap_or_else(|| "latexmk".into());
        Self::con_programa(programa, vec![])
    }

    pub fn con_programa(programa: impl Into<OsString>, pre_args: Vec<OsString>) -> Self {
        Builder { estado: Arc::new(Mutex::new(None)), siguiente: AtomicU64::new(1), programa: programa.into(), pre_args }
    }

    pub fn is_running(&self) -> bool {
        self.estado.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    /// El build de F1: perfil sin flags ni partes.
    pub fn start(&self, root: &Path, root_rel: &str, perfil: &str, sink: Sink) -> Result<u64> {
        self.start_with(root, &RunSpec::simple(perfil, root_rel)?, sink, &|| Ok(()))
    }

    /// Lanza el build y devuelve su id enseguida; los eventos llegan por `sink` desde otro hilo. Los errores que se
    /// pueden saber antes de lanzar (ocupado, ruta inválida, sin latexmk) vuelven acá.
    ///
    /// `antes` corre una vez comprobado que el builder está libre y que la raíz existe, y antes de escribir el driver:
    /// es donde se limpian y se siembran los auxiliares. Tiene que ir después de la comprobación de "ocupado", porque
    /// borrar los `.aux` de un perfil mientras otro build los está usando sería destructivo.
    pub fn start_with(&self, root: &Path, spec: &RunSpec, sink: Sink, antes: &dyn Fn() -> Result<()>) -> Result<u64> {
        let mut guardia = self.estado.lock().map_err(|_| Error::Other("build state poisoned".into()))?;
        if guardia.is_some() {
            return Err(Error::Busy);
        }
        let raiz = fsio::resolver(root, &spec.root_rel, false)?;
        if !raiz.is_file() {
            return Err(Error::NotFound(spec.root_rel.clone()));
        }
        let mut args = latexmk_args_for(&spec.perfil, &spec.engine, spec.shell_escape)?;
        let una_pasada = spec.una_pasada;
        if una_pasada {
            // Antes del archivo (el último argumento). Sin comillas en el código: Windows se las come (ver el doctor).
            let archivo = args.pop().unwrap_or_default();
            args.extend(["-e".to_string(), "$max_repeat=1; $bibtex_use=0;".to_string(), archivo]);
        }
        // TeX Live builds the `.fls` name from the `-fmt=` path and puts the output directory in front: the file cannot be created and
        // pdflatex exits without a log. There the format goes by name and its folder through `TEXFORMATS`; MiKTeX keeps the path.
        let mut carpeta_del_formato = None;
        if let Some(f) = &spec.formato {
            let archivo = args.pop().unwrap_or_default();
            let f = match (cfg!(windows), f.rsplit_once('/')) {
                (false, Some((dir, nombre))) => {
                    carpeta_del_formato = Some(dir.to_string());
                    nombre.to_string()
                }
                _ => f.clone(),
            };
            args.extend([format!("-latexoption=-fmt={f}"), archivo]);
        }
        antes()?;
        write_if_changed(&root.join(driver_rel(&spec.perfil)), &spec.driver)?;
        write_if_changed(&root.join(".latexfrog").join("latexmkrc"), &render_latexmkrc())?;

        let mut cmd = Command::new(&self.programa);
        cmd.args(&self.pre_args)
            .args(&args)
            .current_dir(root)
            .env("LV_PERFIL", &spec.perfil)
            // TeX Live no conoce `-max-print-line` (avisa y sigue con el log cortado a 79 columnas): se lo pide por el entorno,
            // que MiKTeX ignora y que alcanza también a los pdflatex que lanzan pgf y biber.
            .env("max_print_line", "10000")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = carpeta_del_formato {
            let resto = std::env::var("TEXFORMATS").unwrap_or_default();
            cmd.env("TEXFORMATS", format!("{dir}:{resto}"));
        }
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let inicio_sistema = SystemTime::now();
        let inicio = Instant::now();
        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                Error::NoLatexmk(format!("{}: not in the PATH (is MiKTeX or TeX Live installed?)", self.programa.to_string_lossy()))
            }
            _ => Error::NoLatexmk(e.to_string()),
        })?;
        // Todo el árbol de latexmk en un Job Object: cancelar lo mata entero y, si la app muere, también.
        let job = Job::new().filter(|j| j.assign(&child)).map(Arc::new);

        let id = self.siguiente.fetch_add(1, Ordering::Relaxed);
        let cancelado = Arc::new(AtomicBool::new(false));
        *guardia = Some(Activo { pid: child.id(), cancelado: cancelado.clone(), job: job.clone() });
        drop(guardia);

        let (tx, rx) = mpsc::channel::<String>();
        let lectores: Vec<_> = [
            child.stdout.take().map(|o| (Box::new(o) as Box<dyn Read + Send>, tx.clone())),
            child.stderr.take().map(|e| (Box::new(e) as Box<dyn Read + Send>, tx.clone())),
        ]
        .into_iter()
        .flatten()
        .map(|(r, t)| std::thread::spawn(move || leer_flujo(r, t)))
        .collect();
        drop(tx); // sin esto el canal nunca se desconecta

        let estado = self.estado.clone();
        let cmdline = format!(
            "{} {}",
            self.programa.to_string_lossy(),
            self.pre_args.iter().map(|a| a.to_string_lossy().to_string()).chain(args).collect::<Vec<_>>().join(" ")
        );
        let perfil = spec.perfil.clone();
        let reintento = spec.retry;
        let pdf_ruta = root.join(pdf_rel(&perfil));
        let pdf_relativo = pdf_rel(&perfil);

        std::thread::spawn(move || {
            sink(BuildEvent::Started { id, perfil: perfil.clone(), cmdline, retry: reintento });
            let mut buf = String::new();
            let mut ultimo = Instant::now();
            let mut contador = Contador::default();
            loop {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(s) => {
                        contador.push(&s);
                        buf.push_str(&s);
                        // La pasada, la herramienta y la figura que pgf está cocinando se avisan apenas se ven (la barra las muestra).
                        for nv in contador.tomar_novedades() {
                            sink(match nv {
                                Novedad::Regla { n, regla } => BuildEvent::Pass { id, n, tool: regla },
                                Novedad::Figura { n, nombre } => BuildEvent::Figure { id, n, name: crate::figures::nombre_corto(&nombre).to_string() },
                            });
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if !buf.is_empty() && (ultimo.elapsed() >= Duration::from_millis(50) || buf.len() >= 64 * 1024) {
                    sink(BuildEvent::Log { id, text: std::mem::take(&mut buf) });
                    ultimo = Instant::now();
                }
            }
            if !buf.is_empty() {
                sink(BuildEvent::Log { id, text: std::mem::take(&mut buf) });
            }
            for l in lectores {
                let _ = l.join();
            }
            let status = child.wait();
            let code = status.as_ref().ok().and_then(|s| s.code());
            let fue_cancelado = cancelado.load(Ordering::SeqCst);
            let existe = pdf_ruta.is_file();
            let updated = std::fs::metadata(&pdf_ruta).and_then(|m| m.modified()).is_ok_and(|m| m >= inicio_sistema);
            // Con una sola pasada latexmk sale con 12 («hacían falta más pasadas»): es lo esperado si el PDF se escribió ahora.
            let ok = !fue_cancelado && existe && (code == Some(0) || (una_pasada && code == Some(12) && updated));
            // Se libera antes de avisar: quien reciba `Finished` puede lanzar otro build enseguida.
            if let Ok(mut g) = estado.lock() {
                *g = None;
            }
            // El Job se cierra acá: lo que haya quedado vivo del árbol muere con él.
            drop(job);
            // Mismo hilo que los `Log`: el final nunca llega antes que las últimas líneas.
            sink(BuildEvent::Finished {
                id,
                perfil,
                ok,
                code,
                cancelled: fue_cancelado,
                ms: inicio.elapsed().as_millis() as u64,
                pdf: existe.then_some(pdf_relativo),
                updated,
                passes: contador.pasadas,
                truncated_aux: contador.truncado,
                repaired: reintento,
                errors: 0,
                warnings: 0,
                badboxes: 0,
                herramientas: contador.herramientas(Instant::now()),
                engine_crashed: contador.motor_caido,
                figuras: contador.figuras,
            });
        });
        Ok(id)
    }

    /// Cancela el build en curso matando todo el árbol (latexmk lanza perl, pdflatex, biber...). Devuelve si había uno.
    /// El Job Object lo hace por el sistema; `taskkill /T` queda de respaldo para lo que se haya escapado antes de que
    /// el hijo entrara en el Job.
    pub fn cancel(&self) -> bool {
        let Ok(g) = self.estado.lock() else { return false };
        let Some(a) = g.as_ref() else { return false };
        a.cancelado.store(true, Ordering::SeqCst);
        if let Some(j) = &a.job {
            j.terminate();
        }
        matar_arbol(a.pid);
        true
    }
}

#[cfg(windows)]
fn matar_arbol(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[cfg(not(windows))]
fn matar_arbol(pid: u32) {
    let _ = Command::new("kill").args(["-TERM", &format!("-{pid}")]).status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_reads_its_copies_only_while_it_is_read() {
        let s = DriverSpec {
            perfil: "p".into(),
            root_rel: "main.tex".into(),
            cargadores: vec![("subfile".into(), crate::graph::Gate { arity: 1, arg: 0 })],
            copias_en_partes: vec![
                ("contents/G2/main".into(), "contents/G2/main.tex".into(), ".latexfrog/piezas/p/contents/G2/main.tex".into()),
                ("contents/G2/main".into(), "contents/G2/exercise-list.tex".into(), ".latexfrog/piezas/p/contents/G2/exercise-list.tex".into()),
            ],
            ..Default::default()
        };
        let d = render_driver_spec(&s).unwrap();
        assert!(d.contains("\\renewcommand\\subfile[1]{\\lvEntra{#1}\\lvMarcasubfile{#1}\\lvSale}"), "{d}");
        // by the file's name alone, which is how the kernel knows it: declared on entering the part, taken back on leaving it
        assert!(
            d.contains("\\expandafter\\def\\csname lvCopias@contents/G2/main\\endcsname{\\declare@file@substitution{main.tex}{.latexfrog/piezas/p/contents/G2/main.tex}\\declare@file@substitution{exercise-list.tex}{.latexfrog/piezas/p/contents/G2/exercise-list.tex}}"),
            "{d}"
        );
        assert!(d.contains("\\csname lvSinCopias@contents/G2/main\\endcsname{\\undeclare@file@substitution{main.tex}\\undeclare@file@substitution{exercise-list.tex}}"), "{d}");
        // nothing of this without copies
        let d = render_driver_spec(&DriverSpec { copias_en_partes: vec![], ..s.clone() }).unwrap();
        assert!(!d.contains("lvEntra"), "{d}");
        // a part's name that could break the driver is refused
        let mal = DriverSpec { copias_en_partes: vec![("a}b".into(), "a.tex".into(), ".latexfrog/piezas/p/a.tex".into())], ..s };
        assert!(render_driver_spec(&mal).is_err());
    }

    #[test]
    fn lives_driver_has_every_line_of_the_profiles_driver_and_only_live_adds_the_picture_names() {
        let s = DriverSpec {
            perfil: "p".into(),
            root_rel: "main.tex".into(),
            partial: true,
            flags: vec!["Uno".into()],
            includeonly: Some(vec!["Cap/uno".into()]),
            excluidas: vec!["Cap/dos".into()],
            cargadores: vec![("Ejercicio".into(), crate::graph::Gate { arity: 1, arg: 0 })],
            solo_cache: true,
            omitir: vec![crate::piezas::Pieza::Toc],
            sustituciones: vec![("cuerpo.tex".into(), ".latexfrog/piezas/p/cuerpo.tex".into()), ("x.tex".into(), ".latexfrog/piezas/p/x.tex".into())],
            ..Default::default()
        };
        let perfil = render_driver_spec(&s).unwrap();
        let c = CargaLive { origen: "cuerpo.tex", pre: ".latexfrog/build/live/lv-live-pre-X.tex", resto: ".latexfrog/build/p/lv-p-live-resto.tex", lee_perfil: false };
        let live = render_driver_live(&s, &c).unwrap();
        let (pre, cuerpo) = live.split_once("\\begin{document}\n").unwrap();
        assert!(pre.contains(SALIDA_DE_PGF) && pre.contains(IMAGENES_DE_PGF_EN_EL_LOG), "{live}");
        assert!(!perfil.contains("<use ") && !perfil.contains("lvIncludeonly"), "{perfil}");
        // what Live moves after `\begin{document}` or reads from its own copy; every other line is the same, in the same order
        let movidas = ["% .latexfrog", crate::piezas::MARCA_DEL_DRIVER, "\\AddToHook{begindocument/before}{\\RenewDocumentCommand", "\\AddToHook{begindocument/before}{\\includeonly", "\\def\\lvPerfil", "\\expandafter\\def\\csname lvParte@", "\\declare@file@substitution{cuerpo.tex}"];
        let comunes: Vec<&str> = perfil.lines().filter(|l| !movidas.iter().any(|m| l.starts_with(m))).collect();
        let en_live: Vec<&str> = pre.lines().filter(|l| comunes.contains(l)).collect();
        assert_eq!(en_live, comunes, "{live}");
        assert!(cuerpo.starts_with("\\def\\lvPerfil{p}\n\\RenewDocumentCommand\\tableofcontents{}{}\n\\lvIncludeonly{Cap/uno}\n"), "{cuerpo}");
        assert!(pre.contains("\\declare@file@substitution{cuerpo.tex}{.latexfrog/build/live/lv-live-pre-X.tex}") && pre.ends_with("\\input{\"main\"}\n"), "{pre}");
    }

    #[test]
    fn the_aux_of_a_part_left_out_is_read_without_its_contents_lines() {
        let s = DriverSpec {
            perfil: "p".into(),
            root_rel: "main.tex".into(),
            includeonly: Some(vec!["Cap/uno".into()]),
            excluidas: vec!["Cap/dos".into(), "Secciones/Aproximación de Cauer".into()],
            ..Default::default()
        };
        let d = render_driver_spec(&s).unwrap();
        assert!(d.contains("\\expandafter\\def\\csname lv@fuera@\\detokenize{Cap/dos.aux}\\endcsname{}"), "{d}");
        assert!(d.contains("\\csname lv@fuera@\\detokenize{Secciones/Aproximación de Cauer.aux}\\endcsname"), "{d}");
        assert!(!d.contains("lv@fuera@\\detokenize{Cap/uno"), "{d}");
        assert!(d.contains("\\let\\@writefile\\@gobbletwo"), "{d}");
        // all parts in: nothing
        let todo = render_driver_spec(&DriverSpec { excluidas: vec![], ..s }).unwrap();
        assert!(!todo.contains("lv@fuera"), "{todo}");
    }

    #[test]
    fn a_loader_part_left_out_is_skipped_by_wrapping_its_macro() {
        let s = DriverSpec {
            perfil: "p".into(),
            root_rel: "main.tex".into(),
            includeonly: Some(vec!["fd-par".into()]),
            cargadores: vec![("Ejercicio".into(), crate::graph::Gate { arity: 1, arg: 0 })],
            ..Default::default()
        };
        let d = render_driver_spec(&s).unwrap();
        assert!(d.contains("\\expandafter\\def\\csname lvParte@fd-par\\endcsname{}"), "{d}");
        assert!(
            d.contains("\\AddToHook{begindocument/before}{\\ifdefined\\lvCargaEjercicio\\else\\NewCommandCopy\\lvCargaEjercicio\\Ejercicio\\renewcommand\\Ejercicio[1]{\\ifcsname lvParte@#1\\endcsname\\lvCargaEjercicio{#1}\\else\\begingroup\\setbox0\\vbox{\\def\\input##1{}\\lvCargaEjercicio{#1}}\\endgroup\\fi}\\fi}"),
            "{d}"
        );
        // without a selection nothing is wrapped
        let todo = render_driver_spec(&DriverSpec { includeonly: None, ..s }).unwrap();
        assert!(!todo.contains("lvCarga"), "{todo}");
    }

    #[test]
    fn circuitikz_pictures_go_through_the_externalized_tikzpicture() {
        let f = FigureInject { dir: "figuras-cache".into(), sello: "ABC123".into(), solo_en_figure: true, lista: false, slugs: vec![] };
        let l = render_figuras(&f).unwrap().join("\n");
        assert!(l.contains("\\AddToHook{package/circuitikz/after}{\\def\\circuitikz{"), "{l}");
        assert!(l.contains("{\\end{circuitikz}}\\tikzpicture}\\def\\endcircuitikz{\\endtikzpicture}}"), "{l}");
        assert!(l.contains("\\ifdefined\\tikzexternalrealjob\\AtBeginDocument{\\DisableGenericHook{shipout/background}"), "{l}");
    }

    #[test]
    fn a_file_with_accents_names_its_figures_and_one_with_a_brace_does_not() {
        let slugs = vec![
            ("Secciones/Aproximación de Butterworth.tex".to_string(), "aproximaci-n-de-butterworth".to_string()),
            ("Secciones/raro{x}.tex".to_string(), "raro-x".to_string()),
        ];
        let f = FigureInject { dir: "figuras-cache".into(), sello: "ABC123".into(), solo_en_figure: true, lista: false, slugs };
        let l = render_figuras(&f).unwrap().join("\n");
        // both sides of the key go through \detokenize: the driver's accented letters and \CurrentFile's bytes then match
        assert!(l.contains("\\expandafter\\def\\csname lvslug@\\detokenize{Secciones/Aproximación de Butterworth.tex}\\endcsname{aproximaci-n-de-butterworth}"), "{l}");
        assert!(l.contains("\\expandafter\\def\\csname lvslug@\\detokenize{./Secciones/Aproximación de Butterworth.tex}\\endcsname"), "{l}");
        assert!(l.contains("\\edef\\lvClave{\\detokenize\\expandafter{\\expanded{"), "{l}");
        assert!(!l.contains("raro"), "{l}");
    }

    #[test]
    fn chunker_no_parte_un_caracter_entre_bloques() {
        let bytes = "añb€".as_bytes(); // ñ = 2 bytes, € = 3 bytes
        for corte in 1..bytes.len() {
            let mut c = Utf8Chunker::default();
            let mut s = c.push(&bytes[..corte]);
            s.push_str(&c.push(&bytes[corte..]));
            s.push_str(&c.finish());
            assert_eq!(s, "añb€", "corte en {corte}");
        }
    }

    #[test]
    fn chunker_reemplaza_los_bytes_invalidos_y_sigue() {
        let mut c = Utf8Chunker::default();
        assert_eq!(c.push(b"ab\xFF\xFEcd"), "ab\u{FFFD}\u{FFFD}cd");
        // Una secuencia que queda abierta al terminar la salida se cierra con un reemplazo.
        let mut c = Utf8Chunker::default();
        assert_eq!(c.push(&[b'a', 0xE2, 0x82]), "a");
        assert_eq!(c.finish(), "\u{FFFD}");
    }

    #[test]
    fn el_driver_define_el_perfil_y_carga_la_raiz_con_tildes_y_espacios() {
        let d = render_driver("completo", "Funciones de Aproximación.tex").unwrap().replace(&format!("{SALIDA_DE_PGF}\n"), "");
        assert_eq!(
            d,
            "% .latexfrog/drivers/lv-completo.tex (generado por Latex Frog, no editar)\n\\def\\lvPerfil{completo}\n\\def\\lvParcial{0}\n\\input{\"Funciones de Aproximación\"}\n"
        );
        assert!(!d.contains("CompilacionReducida"));
        assert!(render_driver("completo", "Secciones/x.tex").unwrap().contains("\\input{\"Secciones/x\"}"));
    }

    #[test]
    fn el_driver_rechaza_raices_que_rompen_input_y_perfiles_raros() {
        for malo in ["a#b.tex", "100%.tex", "a{b}.tex", "a\"b.tex", "a~b.tex", "a^b.tex", "a$b.tex"] {
            assert!(matches!(render_driver("completo", malo), Err(Error::InvalidPath(_))), "{malo}");
        }
        for perfil in ["", "con espacio", "tilde-ñ", "a/b"] {
            assert!(render_driver(perfil, "main.tex").is_err(), "{perfil:?}");
        }
    }

    #[test]
    fn the_latexmkrc_environment_comes_back_in_hex_and_survives_the_ansi_code_page() {
        // "C:/Ñ/style//;" in UTF-8, and "C:/á" as the ANSI code page writes it (0xE1).
        let utf8: String = "C:/Ñ/style//;".bytes().map(|b| format!("{b:02x}")).collect();
        let salida = format!("Rc files read:\nLVENV TEXINPUTS {utf8}\r\nLVENV TTFONTS 433a2fe1\nLVENV BIBINPUTS \nnoise\n");
        assert_eq!(
            parsear_entorno(&salida),
            vec![("TEXINPUTS".into(), "C:/Ñ/style//;".into()), ("TTFONTS".into(), "C:/á".into()), ("BIBINPUTS".into(), String::new())]
        );
    }

    #[test]
    fn el_rc_pone_la_salida_por_perfil_y_texinputs() {
        let rc = render_latexmkrc();
        assert!(rc.contains("$out_dir = \".latexfrog/build/$p\";"));
        assert!(rc.contains("$aux_dir = \".latexfrog/build/$p\";"));
        assert!(rc.contains("TEXINPUTS"));
        // The driver lives in `.latexfrog/drivers`: a project's `$do_cd = 1` would run TeX there.
        assert!(rc.contains("$do_cd = 0;"));
        // latexmk corre makeindex desde el directorio de salida: el estilo del proyecto se busca en la raíz.
        assert!(rc.contains("$ENV{INDEXSTYLE} = getcwd()"));
        assert!(rc.contains("$ENV{BIBINPUTS} = getcwd()"));
        assert!(rc.ends_with('\n') && !rc.contains('\r'));
    }

    #[test]
    fn la_linea_de_comandos_usa_latexoption_y_no_redefine_pdflatex() {
        let a = latexmk_args("completo");
        assert!(a.contains(&"-latexoption=-max-print-line=10000".to_string()));
        assert!(!a.iter().any(|x| x.contains("$pdflatex") || x.starts_with("-pdflatex")));
        assert_eq!(a.last().unwrap(), ".latexfrog/drivers/lv-completo.tex");
        // MiKTeX's lualatex does not start with it.
        let l = latexmk_args_for("completo", "lualatex", true).unwrap();
        assert!(!l.iter().any(|x| x.contains("max-print-line")), "{l:?}");
        assert!(l.contains(&"-r".to_string()) && l.last().unwrap() == ".latexfrog/drivers/lv-completo.tex");
    }

    #[test]
    fn a_crashed_engine_is_a_return_code_other_than_a_plain_tex_error() {
        let ejecutar = |texto: &str| {
            let mut c = Contador::default();
            c.push(texto);
            c.motor_caido
        };
        assert!(!ejecutar("  pdflatex: Command for 'pdflatex' gave return code 1\n"), "a TeX error is code 1");
        assert!(!ejecutar("Run number 1 of rule 'pdflatex'\n"));
        assert!(ejecutar("  pdflatex: Command for 'pdflatex' gave return code 255\n"));
        assert!(ejecutar("  pdflatex: Command for 'pdflatex' gave return code 127\n"));
        // the line may arrive in pieces
        let mut c = Contador::default();
        c.push("  pdflatex: Command for 'pdflatex' gave ret");
        c.push("urn code 255\n");
        assert!(c.motor_caido);
    }

    #[test]
    fn contador_cuenta_pasadas_y_agujas_partidas_entre_fragmentos() {
        let log = "Run number 1 of rule 'pdflatex'\nxx Run number 2 of rule 'pdflatex'\nRun number 1 of rule 'biber'\n! File ended while scanning use of \\@newl@bel.\n";
        for corte in 0..=log.len() {
            if !log.is_char_boundary(corte) {
                continue;
            }
            let mut c = Contador::default();
            c.push(&log[..corte]);
            c.push(&log[corte..]);
            assert_eq!(c.pasadas, 2, "corte en {corte}");
            assert!(c.truncado, "corte en {corte}");
        }
        let mut c = Contador::default();
        c.push("todo bien, Run number 1 of rule 'xelatex'\n");
        c.push(&"x".repeat(500));
        c.push("File ended while scanning use of \\BKM@entry");
        assert_eq!((c.pasadas, c.truncado), (1, true));
        let mut c = Contador::default();
        c.push("File ended while scanning use of \\foo");
        assert!(!c.truncado, "otros errores de fin de archivo no disparan la reparación");
    }

    #[test]
    fn el_contador_avisa_cada_regla_con_su_vez_y_cada_figura_que_pgf_lanza_en_orden() {
        let mut c = Contador::default();
        c.push("Run number 1 of rule 'pdflatex'\n");
        c.push("Run number 1 of rule 'pdflatex'\n"); // el mismo texto otra vez es otra línea: otra pasada
        assert_eq!(
            c.tomar_novedades(),
            [Novedad::Regla { n: 1, regla: "pdflatex".into() }, Novedad::Regla { n: 2, regla: "pdflatex".into() }]
        );
        assert!(c.tomar_novedades().is_empty(), "lo avisado no se repite");
        // Dos herramientas distintas cuentan cada una por su lado; las figuras de pgf, en el orden en que se lanzan y sin repetir.
        c.push("Run number 1 of rule 'biber'\nInvoking: pdflatex -jobname \"figuras-cache/C7C9E7-butter-0\" x\n");
        c.push("Invoking: pdflatex -jobname \"figuras-cache/C7C9E7-butter-1\" x\nInvoking: pdflatex -jobname \"figuras-cache/C7C9E7-butter-0\" x\n");
        assert_eq!(
            c.tomar_novedades(),
            [
                Novedad::Regla { n: 1, regla: "biber".into() },
                Novedad::Figura { n: 1, nombre: "figuras-cache/C7C9E7-butter-0".into() },
                Novedad::Figura { n: 2, nombre: "figuras-cache/C7C9E7-butter-1".into() },
            ]
        );
        assert_eq!(c.pasadas, 2);
        assert_eq!(c.figuras.len(), 2);
    }

    #[test]
    fn las_novedades_se_ven_aunque_la_linea_llegue_partida_entre_dos_fragmentos() {
        let mut c = Contador::default();
        c.push("Run number 3 of ru");
        assert!(c.tomar_novedades().is_empty(), "la línea todavía no terminó");
        c.push("le 'pdflatex'\nInvoking: pdflatex -jobname \"figuras-cache/AB12CD-cap");
        assert_eq!(c.tomar_novedades(), [Novedad::Regla { n: 1, regla: "pdflatex".into() }], "la 3.ª del texto, pero la 1.ª que el contador vio");
        c.push("-0\" x\n");
        assert_eq!(c.tomar_novedades(), [Novedad::Figura { n: 1, nombre: "figuras-cache/AB12CD-cap-0".into() }]);
    }

    #[test]
    fn el_driver_con_flags_y_partes_sigue_el_orden_medido_en_s4() {
        let d = render_driver_spec(&DriverSpec {
            perfil: "parcial".into(),
            root_rel: "Funciones de Aproximación.tex".into(),
            partial: true,
            flags: vec!["CompilacionReducida".into(), "TikzExternalizar".into()],
            marca: None,
            includeonly: Some(vec!["Secciones/Desnormalización".into(), "Secciones/Uno".into()]),
            excluidas: vec![],
            cargadores: vec![],
            draft_images: true,
            figuras: None,
            solo_cache: false,
            fragmento: false,
            omitir: vec![],
            sustituciones: vec![],
            copias_en_partes: vec![],
        })
        .unwrap()
        .replace(&format!("{SALIDA_DE_PGF}\n"), "");
        assert_eq!(
            d,
            "% .latexfrog/drivers/lv-parcial.tex (generado por Latex Frog, no editar)\n\\def\\lvPerfil{parcial}\n\\def\\lvParcial{1}\n\\PassOptionsToPackage{draft}{graphicx}\n\\PassOptionsToPackage{draft}{graphics}\n\\def\\CompilacionReducida{}\n\\def\\TikzExternalizar{}\n\\AddToHook{begindocument/before}{\\includeonly{Secciones/Desnormalización,Secciones/Uno}}\n\\input{\"Funciones de Aproximación\"}\n"
        );
    }

    /// The watermark is drawn by the kernel's shipout hook, its text as plain text with its fields, and nothing of the document changes.
    #[test]
    fn the_watermark_is_plain_text_with_fields_drawn_under_every_page() {
        let w: crate::config::WatermarkCfg =
            serde_json::from_str(r##"{ "text": "50% {profile} - {date} - p. {page} {x} #1", "position": "bottom-right", "color": "#cc0000", "opacity": 40, "bold": true }"##).unwrap();
        let d = render_driver_spec(&DriverSpec { perfil: "p".into(), root_rel: "main.tex".into(), marca: Some((w, "Draft & co".into())), ..Default::default() }).unwrap();
        assert!(d.contains("\\def\\lv@marca{50\\% Draft \\& co - \\ifdefined\\today\\today\\else\\number\\year-\\number\\month-\\number\\day\\fi - p. \\thepage \\{x\\} \\#1}"), "{d}");
        assert!(d.contains("\\definecolor{lvMarca}{HTML}{CC0000}"), "{d}");
        assert!(d.contains("\\AddToHook{shipout/background}"), "{d}");
        assert!(d.contains("\\makebox(0,0)[br]{\\rotatebox{0}{\\scalebox{0.9}{\\normalfont\\fontsize{10}{12}\\selectfont\\bfseries\\color{lvMarca!40!white}\\lv@marca}}}"), "{d}");
        assert!(d.find("watermark").unwrap() < d.find("\\input{").unwrap(), "before the document: {d}");
        // off: nothing
        let off: crate::config::WatermarkCfg = serde_json::from_str(r#"{ "text": "x", "on": false }"#).unwrap();
        assert!(!off.on);
    }

    #[test]
    fn un_perfil_que_solo_consume_el_cache_pone_el_modo_de_pgf_antes_de_begin_document() {
        let mut s = DriverSpec { perfil: "completo".into(), root_rel: "main.tex".into(), flags: vec!["TikzExternalizar".into()], ..Default::default() };
        assert!(!render_driver_spec(&s).unwrap().contains("graphics if exists"));
        s.solo_cache = true;
        let d = render_driver_spec(&s).unwrap();
        let hook = "\\AddToHook{begindocument/before}{\\tikzset{external/mode=graphics if exists}}";
        assert!(d.contains(hook));
        assert!(d.find(hook).unwrap() < d.find("\\input{").unwrap(), "el hook va antes de cargar la raíz: {d}");
    }

    #[test]
    fn el_driver_rechaza_lo_que_romperia_tex() {
        let base = || DriverSpec { perfil: "p".into(), root_rel: "main.tex".into(), ..Default::default() };
        let marca = |f: &dyn Fn(&mut crate::config::WatermarkCfg)| {
            let mut w: crate::config::WatermarkCfg = serde_json::from_str(r#"{ "text": "Draft" }"#).unwrap();
            f(&mut w);
            let mut s = base();
            s.marca = Some((w, "P".into()));
            render_driver_spec(&s)
        };
        assert!(marca(&|_| {}).is_ok());
        assert!(marca(&|w| w.text = " ".into()).is_err(), "no text");
        assert!(marca(&|w| w.text = "a\nb".into()).is_err(), "two lines");
        assert!(marca(&|w| w.color = "red".into()).is_err());
        assert!(marca(&|w| w.opacity = 0).is_err());
        for parte in ["a,b", "a}", "%x", ""] {
            let mut s = base();
            s.includeonly = Some(vec![parte.into()]);
            assert!(render_driver_spec(&s).is_err(), "parte {parte:?}");
        }
        let mut s = base();
        s.flags = vec!["con espacio".into()];
        assert!(render_driver_spec(&s).is_err());
        let mut s = base();
        s.includeonly = Some(vec![]);
        assert!(render_driver_spec(&s).unwrap().contains("\\includeonly{}"), "ninguna parte es válido (vista previa de fragmento)");
    }

    #[test]
    fn los_argumentos_siguen_al_motor_y_al_shell_escape() {
        let a = latexmk_args_for("rapido", "xelatex", true).unwrap();
        assert_eq!(a[0], "-xelatex");
        assert_eq!(a[1], "-shell-escape");
        assert_eq!(a.last().unwrap(), ".latexfrog/drivers/lv-rapido.tex");
        let a = latexmk_args_for("p", "lualatex", false).unwrap();
        assert_eq!(a[0], "-lualatex");
        assert!(!a.contains(&"-shell-escape".to_string()));
        assert!(latexmk_args_for("p", "word", false).is_err());
    }
}
