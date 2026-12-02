# Piano: unione HDR in Lumen

Stato: **approvato dall'utente il 2026-11-06** (le domande aperte del §11 restano da chiarire). Nessun codice scritto. Da iniziare dopo il merge del branch `masks` (tocca `pipeline/src/lib.rs`, che le maschere hanno appena ristrutturato) e insieme a "Luci/Ombre locali", che qui è un prerequisito (Fase 0).

Ordine scelto dall'utente: maschere → Luci/Ombre locali → **unione HDR** → focus stacking / panorami. Il modulo di allineamento (`crates/align`) nasce qui e va progettato per essere riusato da quelle due funzioni.

---

## 0. Cosa c'è oggi e cosa ne consegue

Dalla lettura del codice:

| Dove | Fatto rilevante per l'HDR |
|---|---|
| `raw/src/decode.rs` | `load_raw` normalizza (nero/bianco → 0..1 per canale), fa il demosaic (bilineare o half-size 2×2) e **orienta** subito l'immagine. Non conserva il mosaico né una maschera dei fotositi saturi. EXIF letti: ISO, tempo, diaframma, focale, data (`PhotoInfo`). |
| `raw/src/lib.rs` | `Photo::to_working`: un pixel con un canale ≥ `CLIP` (0,995) viene limitato a 1. I dati sono pensati come "1 = clip del sensore". |
| `raw` / rawler | Il decoder DNG di rawler **legge già** i DNG float: `LinearRaw` (3 canali), `SampleFormat` IEEE, strip non compresse o **tile Deflate con predittore floating point 34894/34895, half/24/32 bit**. È esattamente il formato dei DNG HDR di Lightroom (le versioni recenti possono usare JPEG XL lossy, DNG 1.7: rawler 0.8 ha un decompressore JXL, da verificare). |
| `rawler::dng::writer` | `DngWriter` scrive TIFF/DNG: IFD radice, EXIF (`load_metadata(&RawMetadata)`), XMP (tag 700), SubIFD, anteprima JPEG (max 1024 px, ridimensionata con *Nearest*), miniatura. Per i dati float scrive **solo strip f32 non compresse** (`SampleFormat 3`, 32 bit): niente tile, Deflate, predittore o half-float. Il campo `DngWriter::dng` (il `TiffWriter`) è pubblico e `DirectoryWriter::add_tag/add_untyped_tag` accettano qualsiasi tag: possiamo scrivere noi i tile compressi e usare rawler per tutto il resto. Offset a 32 bit (limite 4 GB, non un problema). |
| `pipeline/src/lib.rs` | Ordine: WB → crop → HueSatMap → esposizione (+ `BaselineExposure`) → **spalla** `tanh` sopra 0,7 → LookTable → curva ACR3 → … → Basic **globale** (curva 1D in Melissa). |
| `pipeline/src/tone.rs` | Luci/Ombre sono campane sulla curva globale; la forza di Luci è stata tarata a ±0,02 contro un JPEG: su un RAW ad alta gamma dinamica non recupera nulla. |
| `pipeline/src/local.rs` | Ha già un blur gaussiano O(N) (tre box per asse, `rayon`): è la base per un guided filter. |
| `app` | Worker con mailbox; thread di export con eventi (`export_ui.rs`) che fa da modello per un thread di unione; multiselezione nella filmstrip; overlay rosso delle maschere; `auto.rs` (Auto tono); `LUMEN_SCRIPT`. Il tasto `H` (senza modificatori) è lo strumento Naviga. |
| `app/src/state.rs` | Le impostazioni si leggono **solo dal sidecar** `nome.xmp`, non dall'XMP incorporato in un DNG. |
| `export/src/meta.rs` | Writer EXIF minimale nostro: utile come esempio, ma per il DNG useremo quello di rawler. |

Conseguenze:
1. Serve un caricamento "cattura lineare" che non orienti, conservi la maschera di clipping e i metadati rawler.
2. Il DNG di uscita si scrive con `DngWriter` di rawler + un encoder nostro dei tile (half-float, predittore 34894, Deflate con `flate2`, già nel workspace).
3. Senza Luci/Ombre **locali** un DNG HDR in Lumen sembrerebbe solo una foto con le luci compresse dalla spalla: la Fase 0 è indispensabile.

---

## 1. Funzione per l'utente

Come "Unisci foto → HDR" di Lightroom:

1. Nella filmstrip si selezionano **2–9 scatti** a forcella (⌘/Ctrl-clic, ⇧-clic).
2. **Foto → Unisci foto → HDR…** (⌃H su macOS, Ctrl+H su Windows; `H` da solo resta Naviga), oppure il menu contestuale della filmstrip.
3. Si apre un dialog con l'**anteprima** dell'unione e le opzioni:
   - **Allineamento automatico** (attivo di default; disattivarlo per scatti su cavalletto);
   - **Impostazioni automatiche**: applica Auto tono al risultato (attivo di default, come Lightroom);
   - **Rimozione fantasmi**: Nessuna / Bassa / Media / Alta;
   - **Mostra sovrapposizione fantasmi**: le zone mosse in rosso sull'anteprima;
   - **Ritaglio automatico** dei bordi non coperti da tutti gli scatti: scritto come ritaglio `crs:Crop*` modificabile, non tagliando i pixel;
   - l'elenco degli scatti con l'EV relativo, quale fa da riferimento e una nota se l'EV è stimato dai pixel.
4. **Unisci**: l'unione completa gira in background (avanzamento nella barra di stato, annullabile). Il risultato è `<primo nome>-HDR.dng` (poi `-HDR-2.dng`…) nella cartella degli scatti. Compare nella filmstrip, viene selezionato e si sviluppa come un RAW normale: preset, maschere, export, sidecar.
5. Le modifiche già fatte agli scatti sorgente vengono ignorate, come in Lightroom: l'unione usa i dati RAW.

Fuori dalla prima versione: forcelle JPEG (rifiutate con un messaggio), pile/stack, unione di più forcelle in batch.

---

## 2. Unione nel dominio RAW lineare

### 2.1 Prima o dopo il demosaic? → **Dopo**, in camera RGB lineare, prima di WB e matrici

| | Prima (mosaico CFA) | **Dopo (camera RGB, 3 canali)** |
|---|---|---|
| Allineamento a mano libera | impossibile senza ricampionare il mosaico (i colori si mescolano); solo spostamenti multipli del periodo CFA | warp sub-pixel normale |
| Fantasmi | rilevamento su dati sparsi, più rumoroso | su RGB/luminanza |
| Uscita | DNG CFA, ri-demosaicabile meglio in futuro | DNG `LinearRaw`, come Lightroom |
| Costo/memoria | 1 canale | 3 canali |

Si unisce dopo il demosaic perché l'allineamento a mano libera è il caso principale e perché è anche ciò che fa Lightroom (DNG `LinearRaw`). Il prezzo: la qualità del **demosaic bilineare** resta "cotta" nel DNG (morbidezza, falsi colori sui bordi fini). Lo segno come rischio, con un'evoluzione possibile: un demosaic migliore (RCD) prima dell'unione, in una fase separata.

Si resta **prima del bilanciamento del bianco e delle matrici colore**: i dati restano "camera RGB" e il DNG porta il profilo della fotocamera, quindi WB, profili Adobe (DCP) e preset funzionano come sul RAW originale.

### 2.2 Caricamento: `raw::Capture`

Nuovo `crates/raw/src/capture.rs`, estratto da `load_raw` (che poi lo usa):

```rust
pub struct Capture {
    pub info: PhotoInfo,              // orientation = quella EXIF, NON applicata
    pub data: Image,                  // camera RGB 0..1 (1 = clip), crop di default, non orientata
    pub clipped: Vec<u8>,             // per pixel: 1 se un fotosito saturo (≥ 0,98) cade nel supporto del demosaic
    pub profile: ColorProfile,
    pub as_shot_neutral: Vec3,
    pub cfa: String,
    pub metadata: Option<rawler::decoders::RawMetadata>, // EXIF da ricopiare nel DNG
}
pub fn load_capture(path: &Path, opts: &DecodeOptions) -> Result<Capture, Error>;
```

- La maschera di clipping si calcola **sul mosaico**: il bilineare mescola i vicini, quindi un pixel è "saturo" se lo è un fotosito nel suo 3×3 (5×5 per X-Trans). Così non si pesano colori falsati dal clipping di un solo canale.
- `Photo::load` = `load_capture` + orientamento: nessun cambiamento per il resto dell'app.

### 2.3 Normalizzazione delle esposizioni

Per lo scatto *i*, il valore lineare è `v_i ≈ L · e_i` (finché non satura), con `e_i = t_i · ISO_i / N_i²`.

1. **Da EXIF**: `e_i` da tempo, ISO e diaframma. Riferimento = lo scatto con l'esposizione **mediana** (con 2 scatti, il più scuro; i valori si esprimono in unità del riferimento, `e_ref = 1`).
2. **Raffinamento dai pixel**: i valori EXIF sono nominali (1/125 s è in realtà 1/128, f/5.6 è 5,657). Su copie half-size già allineate, fra scatti adiacenti si prendono i pixel validi in entrambi (canale massimo in [0,03; 0,85], non saturi), si calcola `r = exp(mediana(ln v_j − ln v_i))` sulla somma dei canali e si concatenano i rapporti fino al riferimento.
   - Se |log₂(r_pixel / r_EXIF)| < 0,3 EV → si usa `r_pixel`, più preciso.
   - Se la differenza è maggiore, o l'EXIF manca → si usa `r_pixel` con un avviso, purché i campioni siano ≥ 0,5% dei pixel; altrimenti l'EXIF; senza nessuno dei due si chiede di disattivare la forcella (errore).
   - Tutti gli scatti con la stessa esposizione → avviso "non è una forcella"; l'unione resta possibile e diventa una **media che riduce il rumore**.
3. Il nero viene sottratto in decodifica. I piccoli valori negativi si conservano fino all'uscita, così le ombre non si alzano di livello; si limitano a 0 solo nel DNG.

### 2.4 Pesi per pixel

Stima della radianza: `X(p) = Σ_i w_i(p) · v_i(p)/e_i  /  Σ_i w_i(p)`.

- **Esclusione del clipping**: `h(m) = 1 − smoothstep(0,80; 0,95; m)`, con `m` = canale massimo di `v_i(p)`, e `h = 0` se `clipped_i(p)`. Il peso è per pixel e non per canale, altrimenti un canale saturo sposterebbe la tinta.
- **Preferenza per lo scatto più esposto non saturo**: `w_i = e_i · h(m_i)`. Motivo: con rumore di fotoni la varianza di `v_i/e_i` è ≈ `L/e_i`, quindi il peso a varianza inversa è ∝ `e_i`. Lo scatto più chiaro domina dove è valido, e il passaggio verso quelli più scuri è **continuo**: niente cuciture, a differenza di una scelta netta. Non serve una rampa verso il nero: il fattore `e_i` la rende inutile.
- **Nessuno scatto valido** (saturo anche il più scuro): si usa lo scatto più scuro, portato sul neutro della fotocamera (`v = as_shot_neutral · max_c(v_c/neutral_c)`), così la luce bruciata resta bianca dopo il WB e non diventa magenta.
- Opzionale, se si vedono bordi: sfocare `h` di 1–2 px per assorbire le piccole differenze di demosaic fra gli scatti.

### 2.5 Stessa fotocamera, stesso WB, stesse dimensioni

Si verifica prima di tutto (errori e avvisi in §7.4):

- uguali Make/Model, dimensioni del sensore e del crop, pattern CFA, orientamento;
- focale diversa oltre il 2% → avviso (zoom mosso fra gli scatti);
- il WB su RAW è solo un metadato: il DNG prende l'`AsShotNeutral` del riferimento. ISO diversi sono ammessi (entrano in `e_i`), con un avviso se variano oltre 2 stop (forcella con ISO auto).

### 2.6 Scala di uscita e `BaselineExposure`

Nel DNG float il bianco vale 1,0 (`WhiteLevel` è un intero: si scrive 1). Quindi:

- `s = 1 / percentile_99,99(max_c X)`; i dati scritti sono `X · s` ≤ 1;
- `BaselineExposure_out = BaselineExposure_ref + log₂(1/s)`: a impostazioni zero il DNG appare con la luminosità del riferimento, e le luci sopra 1 restano recuperabili con Esposizione/Luci.

Da verificare (domanda aperta 1) su un DNG HDR fatto da Lightroom con `exiftool -v3`: come Adobe sceglie la scala, il `BaselineExposure`, `LinearResponseLimit` e i tag di rumore.

---

## 3. Allineamento a mano libera: nuovo crate `crates/align`

Dipende solo da `rayon` (niente `raw`), così focus stacking e panorami lo riusano.

### 3.1 Metodo: piramide + **ECC** (Enhanced Correlation Coefficient, Evangelidis & Psarakis 2008), modello omografia

Perché ECC e non feature (ORB/SIFT + RANSAC) per l'HDR:
- è **invariante a guadagno e offset** fotometrici: dopo la normalizzazione per `e_i` le differenze residue (curve del sensore, clipping) sono quasi affini, e le maschere tolgono le zone sature e buie;
- è denso e dà **precisione sub-pixel** (≈ 0,05 px su texture buona), meglio dei punti caratteristici;
- a mano libera i movimenti sono piccoli (pochi % del lato, < 2° di rotazione), dentro il bacino di convergenza di una piramide.

Le feature servono per i panorami (sovrapposizione del 20–40%, traslazioni grandi): vanno in `align::features` (FAST + BRIEF/ORB + RANSAC) nella fase dei panorami, con la stessa interfaccia.

### 3.2 Procedura

1. **Piani di lavoro**: luminanza di ogni scatto (half-size, già calcolata per l'anteprima) divisa per `e_i`, poi `log₂` limitato all'intervallo valido comune. **Maschera di peso**: 0 dove uno dei due scatti è saturo (`h < 0,5`) o sotto il rumore (< 0,01 dopo la normalizzazione).
2. **Piramide gaussiana** ×2 fino a ~128 px di lato lungo.
3. **Inizializzazione grossolana** al livello più piccolo: ricerca esaustiva della traslazione con NCC entro ±12% del lato (pochi ms a 128 px). Niente FFT, quindi niente nuova dipendenza.
4. **ECC inverse compositional** (Jacobiano e Hessiana precalcolati sul riferimento) livello per livello, con un modello crescente: traslazione ai livelli grossolani, poi euclideo, poi omografia sui due livelli più fini. Stop a |Δp| < 1e-3 px o 30 iterazioni.
5. **Raffinamento** sull'half-size (~3000 px per un sensore da 24 MP) con 3–5 iterazioni; al livello finale si lavora sui tile con più gradiente (ad esempio i 64 tile da 128² con più energia) per contenere il costo.
6. **Qualità**: correlazione finale ρ, spostamento degli angoli. Con ρ < 0,85, nessuna convergenza o angoli spostati oltre il 10% → si riprova con un modello più semplice (similitudine, poi traslazione); se fallisce anche così → avviso "allineamento non riuscito per lo scatto X", scatto non allineato e rimozione fantasmi forzata almeno a Media.
7. **Riporto alla piena risoluzione**: `T_full = S · T_half · S⁻¹`, con `S` = scala 2 **con la convenzione del centro pixel** (+0,5). È un errore classico da coprire con un test.

### 3.3 Warp

`warp_rgb` con mappatura inversa per pixel di uscita. **Bicubica Catmull-Rom** 4×4 (il bilineare ammorbidisce: si somma a quello del demosaic), limitata al min/max dei 4 vicini per evitare ringing vicino al clipping. La maschera `clipped` si trasforma con il **massimo** dei 4 vicini. Il warp restituisce anche la **copertura**: dove lo scatto non copre, il suo peso è 0.

Il riferimento non si trasforma e copre tutto, quindi ogni pixel ha almeno una sorgente. Ai bordi resta solo il riferimento, da cui il "Ritaglio automatico" opzionale: il rettangolo massimo, con le proporzioni originali, dentro l'intersezione dei quadrilateri trasformati, scritto come `crs:Crop*`.

### 3.4 API

```rust
pub struct Plane { pub width: usize, pub height: usize, pub data: Vec<f32>, pub weight: Option<Vec<f32>> }
pub enum Model { Translation, Euclidean, Similarity, Homography }
pub struct Transform(pub [[f64; 3]; 3]);           // riferimento → scatto, coordinate pixel (centri a +0,5)
pub struct AlignParams { pub model: Model, pub coarse_search: f32, pub max_iterations: u32, pub tolerance: f64 }
pub struct Alignment { pub transform: Transform, pub correlation: f32, pub converged: bool }
pub fn align(reference: &Plane, moving: &Plane, p: &AlignParams) -> Result<Alignment, AlignError>;
pub fn warp_rgb(src: &[[f32; 3]], w: usize, h: usize, t: &Transform, out_w: usize, out_h: usize) -> (Vec<[f32; 3]>, Vec<bool>);
pub fn warp_plane(...);                            // per maschere e piani
```

File: `lib.rs`, `plane.rs` (piramide, gradienti), `coarse.rs`, `ecc.rs`, `transform.rs` (composizione, scala, angoli), `warp.rs`, poi `features.rs` (panorami).

Per il riuso:
- **focus stacking**: modello `Similarity` per il *focus breathing*, piani = modulo del gradiente invece della luminanza, perché la sfocatura cambia fra gli scatti;
- **panorami**: `features.rs` per l'inizializzazione, ECC per il raffinamento, poi proiezione cilindrica/sferica (fuori da questo piano).

### 3.5 Costi stimati (Apple Silicon, `rayon`)

| Passo | Per scatto, sensore da 24 MP |
|---|---|
| decodifica half-size (già misurata: 60–120 ms su 16 MP) | ~0,15 s |
| piramide + ECC (128 → 1500 px) | ~0,2–0,4 s |
| raffinamento su tile a 3000 px | ~0,2 s |
| warp bicubico piena risoluzione (24 MP × 3 canali) | ~0,3 s |

Obiettivo complessivo: **allineamento < 2 s per 3 scatti**.

---

## 4. Rimozione fantasmi (crate `merge`, `ghost.rs`)

Si lavora sulle copie half-size allineate, ridotte a ~1/4 della piena risoluzione:

1. **Modello del rumore** stimato dalle foto stesse, senza un database delle fotocamere: nelle zone valide di due scatti adiacenti, la varianza della differenza normalizzata, in funzione del livello, approssimata con `σ²(v) = a·v + b`.
2. **Incoerenza**: per ogni scatto *i* ≠ riferimento, e dove entrambi sono validi, `z_i = |X_i − X_ref| / sqrt(σ²_i + σ²_ref)` sulla luminanza. Dove il riferimento è saturo o buio si confronta *i* con lo scatto valido più vicino in esposizione.
3. **Maschera di movimento**: `z > τ`, poi apertura e chiusura morfologica, dilatazione, scarto delle regioni sotto un'area minima, componenti connesse.
4. **Una sola sorgente per regione**: il riferimento se nella regione ha peso medio `h ≥ 0,5`; altrimenti lo scatto con il miglior `mean(e_i · h_i)`, cioè il più esposto non saturo. La regione eredita quella sorgente.
5. **Fusione**: la maschera etichettata si porta a piena risoluzione e si sfuma (gaussiana); `out = (1 − m)·X_merged + m·X_src`. In pratica si usa un secondo accumulatore `G += m_i · v_i/e_i` durante il passo a piena risoluzione (§6.2).

Livelli (percentuali del lato lungo o dell'area, da tarare sulle forcelle sintetiche e reali):

| Livello | τ (z) | apertura | dilatazione | area minima | sfumatura |
|---|---|---|---|---|---|
| Nessuna | — | — | — | — | — |
| Bassa | 6 | 0,2% | 0,3% | 0,05% | 0,5% |
| Media | 4 | 0,2% | 0,6% | 0,02% | 1% |
| Alta | 2,5 | 0,1% | 1,2% | 0,01% | 1,5% |

Il **parallasse** degli oggetti vicini (che un'omografia non modella) emerge come "movimento": la rimozione fantasmi lo corregge, con il costo di zone a sorgente singola più rumorose. È documentato come limite.

La sovrapposizione per l'anteprima è la maschera `m` in rosso, con lo stesso disegno dell'overlay delle maschere.

---

## 5. Formato di uscita

### 5.1 Scelta: **DNG `LinearRaw` 16 bit half-float, tile 256², Deflate + predittore 34894**

| Opzione | Pro | Contro |
|---|---|---|
| **DNG half-float + Deflate** (come Lightroom) | si apre in Lightroom/ACR/darktable/RawTherapee; Lumen lo legge già tramite rawler; ~4–6 byte/pixel; 16 bit float = ~30 stop con 10 bit di mantissa, più che sufficienti | encoder dei tile da scrivere (~150 righe) |
| DNG f32 non compresso (rawler già pronto) | zero codice nuovo per i dati | 12 byte/pixel: **290 MB** a 24 MP |
| Formato interno (EXR, o ricetta = elenco di scatti + trasformazioni) | nessuna questione di compatibilità; la ricetta è piccolissima | Lightroom non lo apre; la ricetta va ricalcolata a ogni apertura (secondi) |

Si sceglie il DNG half-float. L'f32 non compresso resta un'opzione di debug (`--uncompressed`) per isolare problemi dell'encoder.

### 5.2 Nuovo `crates/raw/src/dng_write.rs`

```rust
pub struct LinearDng<'a> {
    pub image: &'a Image,                 // camera RGB 0..1, NON orientata
    pub orientation: Orientation,
    pub make: &'a str, pub model: &'a str,
    pub profile: &'a ColorProfile,        // ColorMatrix/ForwardMatrix/illuminanti/AnalogBalance
    pub as_shot_neutral: Vec3,
    pub baseline_exposure: f64,
    pub metadata: Option<&'a RawMetadata>, // EXIF del riferimento
    pub xmp: Option<&'a [u8]>,            // pacchetto con crs: iniziali + xmp:CreatorTool
    pub preview: Option<&'a image::RgbImage>, // già ridotta a ≤ 1024 px di lato lungo
}
pub enum DngEncoding { HalfDeflate, F32Uncompressed }
pub fn write_linear_dng(path: &Path, dng: &LinearDng, enc: DngEncoding) -> Result<(), Error>;
```

Struttura (tramite `rawler::dng::writer::DngWriter`):
- **IFD0**: miniatura RGB (`thumbnail`), `DNGVersion` 1.6 (lo fissa rawler) / `DNGBackwardVersion` **1.4** (minimo per i float), Make, Model, `UniqueCameraModel` (serve a `pipeline::adobe` e a Lightroom per trovare il DCP *Adobe Standard* della fotocamera), `ColorMatrix1/2`, `CalibrationIlluminant1/2`, `ForwardMatrix1/2` se presenti (`add_tag`, rawler non ha un helper), `AnalogBalance`, `AsShotNeutral`, `BaselineExposure`, `BaselineNoise` (ridotto, es. `1/√n_eff`), `BaselineSharpness` 1, `LinearResponseLimit` 1, `Orientation`, XMP (tag 700), EXIF del riferimento (`load_metadata`), `Software` = "Lumen". `CameraCalibration1/2` **non** si copiano: valgono solo con la firma dell'unità, e lasciarli senza firma è come non averli.
- **SubIFD raw** (`NewSubFileType` 0): `PhotometricInterpretation` 34892, `SamplesPerPixel` 3, `BitsPerSample` 16×3, `SampleFormat` 3×3, `Compression` 8, `Predictor` 34894, `TileWidth/Length` 256, `TileOffsets/ByteCounts`, `PlanarConfiguration` 1, `BlackLevel` 0 (`RepeatDim` 1×1), `WhiteLevel` 1×3, `ActiveArea` e `DefaultCrop*` = immagine intera, `DefaultScale` 1, `BestQualityScale` 1.
- **SubIFD anteprima**: JPEG ≤ 1024 px renderizzato con la nostra pipeline (impostazioni iniziali, sRGB) via `subframe(..).preview()`. La passiamo già ridotta con Lanczos (`export::resize`): così il ridimensionamento *Nearest* di rawler non scatta. La filmstrip di Lumen usa questa anteprima (`embedded_preview`).

**Encoder dei tile** (predittore floating point DNG 34894, *2-byte stride*): per ogni riga del tile, f32 → f16 (crate `half`, MIT/Apache, oppure ~20 righe nostre con arrotondamento al pari più vicino), byte riordinati per significatività (tutti gli MSB della riga, poi tutti gli LSB), differenza orizzontale sui byte, poi zlib (`flate2`, livello 6). I dati si scrivono con `DngWriter::dng.write_data()` raccogliendo gli offset, poi si crea il SubIFD con i tag. Tile in parallelo con `rayon`, scrittura in ordine.

**Test chiave**: round-trip `write_linear_dng` → `Photo::load` (decoder rawler 34894) con errore ≤ precisione half (≈ 5e-4 relativo), per verificare l'encoder contro un decoder indipendente.

### 5.3 Modifiche alla lettura

- `decode.rs`: per i dati `RawImageData::Float` il bianco va forzato a 1,0 se rawler ne riporta un altro (da verificare: senza `WhiteLevel` rawler potrebbe usare `2^bps − 1` e la foto risulterebbe nera).
- `RawInfo.float: bool`, così l'app sa che è un HDR (range Esposizione ±10, §6.3).
- `app/src/state.rs`: per i `.dng` senza sidecar, leggere le impostazioni `crs:` dall'**XMP incorporato** (il crate `xmp` sa già estrarlo: `container.rs`). Le impostazioni iniziali dell'unione (Auto tono, ritaglio) stanno nel DNG, dove le vede anche Lightroom (che ignora i sidecar dei DNG). È anche il comportamento di Lightroom con i DNG già modificati.

### 5.4 Compatibilità con Lightroom

Si verifica a mano dall'utente (apertura in Lightroom/ACR, confronto visivo con la versione unita da Lightroom), più `dng_validate` dell'Adobe DNG SDK se l'utente permette di scaricarlo. Rischio noto: altri programmi mostrano anteprime rosa con DNG float scritti male (succede anche con quelli di Lightroom in Capture One), quindi il round-trip con rawler non basta e serve almeno un controllo in Lightroom.

---

## 6. Pipeline: rendering di un'immagine ad alta gamma dinamica (Fase 0, prerequisito)

### 6.0 Coordinamento con `plan/FILTRI.md`

L'utente ha scelto di fare prima l'HDR. Le Luci/Ombre locali di F0 sono lo stesso lavoro della **fase A** di `plan/FILTRI.md`, quindi si fanno una volta sola, costruendo subito le **fondamenta comuni** del §2 di quel piano (punti 1, 2, 3 e 5):

- **`pipeline::edge`** (`pipeline/src/edge.rs`), modulo riusabile:
  - guided filter rapido, con box filter O(1) per pixel e coefficienti a bassa risoluzione;
  - piramidi gaussiane e laplaciane;
  - **elaborazione a strisce** per la piena risoluzione, con bordo di sovrapposizione pari al raggio e `rayon`;
  - **mappa di peso opzionale** per le maschere.
- Il blur di `local.rs` passa in `edge`, che diventa l'unica base per i filtri spaziali.
- `tonemap.rs` (Luci/Ombre locali) è il primo utente di `edge`. Texture/Chiarezza edge-aware e Rimuovi foschia con *dark channel prior* (il resto della fase A) lo riusano senza rifarlo; la trasmissione della foschia viene rifinita con lo stesso guided filter.
- Il **banco di taratura** `tools/calibrate` (elenco dichiarativo dei riferimenti Lightroom a cursore singolo + ricerca dei parametri con `tools/compare --size`) nasce in F0 con i riferimenti Luci/Ombre. La fase A vi aggiunge Texture, Chiarezza e Foschia.
- Criteri di F0 allineati a quelli della fase A per Luci/Ombre: ΔE medio < 3 a 480 px per ciascun riferimento a cursore singolo, nessun alone su un bordo cielo/edificio.

### 6.1 Luci/Ombre locali edge-aware: nuovo `pipeline/src/tonemap.rs` (su `pipeline::edge`)

Nella pipeline `pass_a` si divide in due, perché serve un passo spaziale **in lineare, prima della spalla**:

```
WB/HueSatMap → esposizione (lineare)  ── pass_a0 (puntuale)
→ tonemap locale: Luci, Ombre (e una parte di Bianchi/Neri) ── NUOVO, spaziale
→ spalla → LookTable → ACR3/curva profilo → Basic restante → curve ── pass_a1 (puntuale)
```

Algoritmo (base/dettaglio in log-luminanza, guidato):
1. `L = log₂(Y)`, con Y luminanza ProPhoto lineare (limitata a 2⁻¹⁶).
2. **Base** `B` = **guided filter** di `L` guidato da `L` stesso (He et al. 2010): edge-aware e O(N) con i box filter che abbiamo già in `local.rs`. Raggio ≈ 2% del lato lungo (scalato con `px` come gli altri raggi), ε ≈ 0,1–0,3 (in stop²). Versione *fast* (He 2015): coefficienti calcolati a 1/4 della risoluzione e interpolati, quindi ~10–20 ms a 2048 px.
3. **Curva sulla base**: Luci < 0 comprime `B` sopra il grigio medio (fino a −k stop in proporzione a quanto `B` supera il pivot), Ombre > 0 solleva `B` sotto il pivot; i parametri si trovano tarando contro Lightroom.
4. `L' = B' + D` con `D = L − B` (dettaglio intatto), guadagno `2^(L'−L)` applicato all'RGB: il rapporto fra i canali si conserva, quindi anche la tinta.
5. Opzione se compaiono aloni: due scale (fine e grossa), oppure un *local Laplacian* (Paris et al. 2011, la famiglia di filtri attribuita a Clarity/Luci di Adobe). Si parte dal guided filter, più semplice.

Le Luci/Ombre globali di `tone::basic` si riducono a un residuo, o spariscono, una volta tarato il locale; le Luci/Ombre delle maschere (`masks.rs`) restano puntuali per ora. Effetto collaterale voluto: anche sui RAW normali Luci/Ombre diventano più simili a Lightroom (il limite documentato in `docs/pipeline.md`).

### 6.2 Valori > 1, esposizione, curva

- **Esposizione** per i DNG float: range dello slider ±10 EV (Lightroom estende il range per gli HDR; il valore esatto è da verificare), deciso in `panels.rs` da `RawInfo.float`.
- **Spalla**: oggi `tanh` sopra 0,7 comprime tutto ciò che supera 1 in pochi punti percentuali. Con il tonemap locale prima, la maggior parte delle luci arriva sotto 1; la spalla resta come rete di sicurezza. Da valutare: il ginocchio che si sposta verso l'alto con Luci negative, e un `Bianchi` che agisca sul punto di bianco reale (percentile alto della base) invece che su 1.
- **`to_working`**: la regola "un canale ≥ 0,995 → limita a 1" sui DNG float tocca solo i pixel davvero saturi (i dati sono ≤ 1 per costruzione), quindi va bene così. Da verificare con un test.
- **Auto tono** (`app/src/auto.rs`): con Luci/Ombre locali le sue regole (Luci se > 3% sopra 0,9, Ombre se > 15% sotto 0,15) diventano efficaci sugli HDR. Si sposta in `pipeline` (es. `pipeline::auto`) per usarlo dal crate `merge`/CLI senza dipendere dall'app.

### 6.3 Taratura contro Lightroom

Con `tools/compare` (ΔE2000) e la stessa ricerca a coordinate usata per le costanti attuali:
- servono export di Lightroom **un cursore alla volta** sullo stesso RAW: Luci −100/−50/+50, Ombre +100/+50/−50, su una foto con forte gamma dinamica (ad esempio il RW2 del GX80 in `samples/pixls` e uno scatto controluce);
- poi il DNG HDR: la stessa forcella unita da Lightroom, sviluppata con Luci −100 / Ombre +100, contro la nostra.

Obiettivo: ΔE medio ≤ 4 sui singoli cursori (oggi 2,8 sul preset completo su JPEG), senza aloni visibili (test sintetico §8).

---

## 7. Integrazione nell'app

### 7.1 Menu e scorciatoie

- Nuovo menu **Foto** (o dentro Strumenti; meglio Foto, come in Lightroom): *Unisci foto ▸ HDR…* (⌃H / Ctrl+H). Attivo solo con 2–9 foto selezionate; altrimenti il tooltip spiega perché.
- Menu contestuale della filmstrip (clic destro): la stessa voce.
- `LUMEN_SCRIPT`: passi `merge hdr [none|low|medium|high]`, `merge wait`, così si può verificare l'interfaccia senza clic.

### 7.2 Nuovo `crates/app/src/merge_ui.rs`

Sul modello di `export_ui.rs`:

```rust
pub struct MergeOptions { pub align: bool, pub auto_tone: bool, pub deghost: Deghost, pub show_ghosts: bool, pub auto_crop: bool }
pub enum MergeEvent {
    Progress { stage: Stage, fraction: f32 },     // Decodifica, Allineamento, Fantasmi, Unione, Scrittura
    Prepared { frames: Vec<FrameInfo>, warnings: Vec<String> }, // EV, riferimento, esito allineamento
    Preview { image: egui::ColorImage, ghosts: Option<egui::ColorImage> },
    Done { path: PathBuf, ms: u128 },
    Failed { error: String },
}
pub fn spawn_merge_session(paths: Vec<PathBuf>, adobe: AdobeProfiles, tx, ctx, cancel: Arc<AtomicBool>) -> MergeSession;
```

- **Sessione del dialog**: un thread decodifica gli scatti in half-size, li valida, li allinea e stima gli EV (*Prepared*); poi tiene in memoria le copie allineate ridotte a 1024 px e ricalcola l'**anteprima** (unione + fantasmi + Auto tono + render della pipeline) a ogni cambio di opzione. Obiettivo < 300 ms per l'aggiornamento e < 2 s per la preparazione di 3 scatti. Fino a *Prepared* il dialog mostra una barra di avanzamento.
- **Unisci**: il dialog si chiude e l'unione completa gira nel thread della sessione, riusando trasformazioni e maschere già calcolate. Avanzamento nella barra di stato, come l'export, con un pulsante Annulla (`cancel`). Al *Done*: nuova scansione della cartella, la nuova foto si apre e si seleziona, la miniatura arriva dall'anteprima incorporata.
- Il worker di render non è coinvolto: l'unione non blocca la modifica di altre foto.

### 7.3 Pipeline del crate `merge` (usata da app e CLI)

Nuovo crate `crates/merge`: `lib.rs` (orchestrazione, `Progress` callback, cancellazione), `bracket.rs` (caricamento, validazione, EV), `exposure.rs` (rapporti dai pixel), `weights.rs`, `ghost.rs`, `hdr.rs` (accumulo), `output.rs` (scala, XMP iniziale, anteprima, `write_linear_dng`).

Due passi, per la memoria:
1. **Passo ridotto** (half-size, tutti gli scatti in memoria: ~3 MP × 12 B × 9 ≈ 330 MB al massimo): allineamento, EV dai pixel, modello del rumore, maschere dei fantasmi e sorgenti.
2. **Passo a piena risoluzione, uno scatto alla volta**: decodifica → warp → accumulo in `Σ w·X` (3×f32), `Σ w` (f32) e `G` dei fantasmi (3×f32). Picco ≈ accumulatori 28 B/px + scatto corrente (mosaico 4 B + RGB 12 B + warp 12 B) ≈ **56 B/px**: 1,3 GB a 24 MP, 2,5 GB a 45 MP. Oltre una soglia (es. 40 MP o poca RAM) si lavora per **bande** di righe, decodificando una volta e tenendo solo le bande: è un rischio, si fa solo se serve.

CLI: `lumen-cli hdr a.CR3 b.CR3 c.CR3 -o out.dng [--no-align] [--deghost medium] [--auto-tone] [--auto-crop] [--uncompressed] [--timings] [--ghost-mask ghosts.png]`.

### 7.4 Errori e avvisi

| Caso | Comportamento |
|---|---|
| < 2 o > 9 foto | voce di menu disattivata, con il motivo nel tooltip |
| un file non RAW (JPEG/TIFF) o un DNG già HDR (float) | errore che elenca i file |
| Make/Model diversi | errore: "scatti di fotocamere diverse: …" |
| dimensioni del sensore/crop o CFA diversi (es. un ritaglio APS-C in camera) | errore |
| orientamento diverso | errore (prima versione), con una nota |
| EXIF mancante | avviso, EV stimato dai pixel; errore se nemmeno la stima riesce |
| stessa esposizione per tutti | avviso, l'unione è una media che riduce il rumore |
| ISO diversi oltre 2 stop, focale diversa | avviso |
| allineamento non riuscito su uno scatto | avviso con il nome, scatto non allineato, fantasmi ≥ Media |
| decodifica fallita, disco pieno, file già esistente | errore / nome con suffisso `-2`; nessun file parziale lasciato (si scrive su `.tmp` e poi si rinomina) |
| annullamento | nessun file scritto |

### 7.5 Documentazione

`docs/merge.md` nuovo (algoritmi, formato DNG, limiti), aggiornamenti in `docs/app.md` (menu, dialog), `docs/pipeline.md` (tonemap locale, HDR), README.

---

## 8. Test e verifica

### 8.1 Forcelle sintetiche (`crates/merge/tests/`, `crates/align/tests/`)

Generatore `tests/common/scene.rs`, deterministico con seed:
- **scena di radianza continua** `R(x, y)`: gradiente da 2⁻⁸ a 2⁶ (14 stop), toppe di colore, texture (somma di sinusoidi + rumore value-noise, per dare presa all'allineamento), bordi netti (gradini per misurare gli aloni), una sorgente luminosa satura in tutti gli scatti;
- **scatti**: per `e_i ∈ {2⁻², 1, 2²}` (anche 5 e 9 scatti, ±1 EV), una trasformazione nota `T_i` (traslazione non intera, es. 3,3 / −7,7 px; rotazione 0,4°; scala 1,002), **campionando la funzione continua** (nessun errore di interpolazione nella verità), poi `v = clip(R·e_i + rumore fotoni/lettura)`, quantizzazione a 14 bit, mosaico RGGB;
- **oggetto in movimento**: un disco in posizione diversa in ogni scatto, con la maschera vera nota;
- due percorsi: in memoria (`Capture` costruite direttamente) per i test rapidi, e su file con DNG CFA sintetici scritti come in `raw/tests/synthetic_dng.rs`, con EXIF (tempo, diaframma, ISO) nell'IFD EXIF, per provare tutta la catena.

### 8.2 Metriche e soglie

| Cosa | Metrica | Soglia |
|---|---|---|
| allineamento | RMS dello spostamento dei 4 angoli rispetto a `T_i` | < 0,1 px (half-size), < 0,25 px piena risoluzione |
| scala del centro pixel | trasformazione half → full su una traslazione nota | errore < 0,05 px |
| radianza | media \|log₂(out/R)\| dove almeno uno scatto è valido | < 0,02 EV |
| gamma dinamica | pixel saturi nel riferimento recuperati | > 99% |
| rumore | SNR nelle ombre rispetto al solo riferimento | ≥ 0,8·√(e_max/e_ref) |
| rapporti senza EXIF | errore degli EV stimati | < 0,03 EV |
| EXIF nominali (1/125 vs 1/128) | correzione dai pixel | errore < 0,02 EV |
| fantasmi | IoU maschera rilevata vs unione delle posizioni del disco (Media) | > 0,8; nell'uscita un solo disco (conteggio dei blob) |
| nessun falso fantasma | scena statica, Alta | area della maschera < 0,5% |
| DNG round-trip | `write` → `Photo::load` | errore relativo ≤ 1e-3; tag (BaselineExposure, matrici, neutro, orientamento) identici |
| tonemap | gradino da 8 stop, Luci −100/Ombre +100 | overshoot (alone) < 2% del salto; contrasto locale della texture nelle luci conservato > 70% |
| prestazioni (CLI `--timings`, release) | 3 × 24 MP | allineamento < 2 s, totale < 8 s, picco memoria < 1,5 GB |

### 8.3 Forcelle reali (da scaricare **solo con il permesso dell'utente**)

- **raw.pixls.us**: campioni CC0 per fotocamera, ma quasi tutti scatti singoli. Utile per provare `Capture`/DNG su molte fotocamere, non per l'HDR.
- **discuss.pixls.us, categoria PlayRaw**: diversi thread con forcelle RAW, licenza dichiarata thread per thread (spesso CC BY-SA; da controllare una per una).
- **Empa HDR Image Database** (Zenodo, CC BY 4.0 secondo la scheda, da verificare): 33 scene a forcella, ma in EXR/HDR/JPEG e non RAW. Utile come scene di riferimento per il tonemap, non per l'unione RAW.
- **Google HDR+ burst dataset**: raffiche RAW DNG con la stessa esposizione, licenza CC BY-SA. Utile per l'allineamento e la media che riduce il rumore, non per gli EV.
- **La cosa migliore**: 2–3 forcelle scattate dall'utente con il GX80 (una a mano libera, una su cavalletto, una con persone o foglie in movimento), più la versione unita da **Lightroom** come riferimento (domanda aperta 1).

---

## 9. Fasi incrementali

Sforzo relativo in "unità" (1 ≈ una sessione di lavoro piena):

| Fase | Contenuto | Fatto quando | Sforzo |
|---|---|---|---|
| **F0** Luci/Ombre locali + fondamenta dei filtri | `pipeline::edge` (guided filter rapido, piramidi, strisce, mappa di peso: §6.0, = fondamenta §2 e parte della fase A di `plan/FILTRI.md`), `tonemap.rs`, divisione di `pass_a`, range Esposizione per i float, Auto tono spostato in `pipeline`, `tools/calibrate` | test di `edge` (identità su immagine piatta, conservazione dei bordi, strisce = immagine intera) e del tonemap (aloni, contrasto locale) verdi; ΔE medio < 3 a 480 px contro gli export di Lightroom a cursore singolo per Luci/Ombre; tempo della preview a 2048 px +≤ 30 ms; docs aggiornati | 3–4 |
| **F1** Cattura e DNG lineare | `raw::capture` (maschera di clipping, niente orientamento), `raw::dng_write` (half + 34894 + Deflate, anteprima, EXIF, XMP), lettura dei float, XMP incorporato in `state.rs` | round-trip verde; un DNG "unito" di un solo scatto si apre in Lumen identico al RAW originale (ΔE < 0,5) **e in Lightroom** (controllo dell'utente) | 2 |
| **F2** Unione senza allineamento | crate `merge`: validazione, EV da EXIF e dai pixel, pesi, scala/BaselineExposure, CLI `lumen-cli hdr --no-align` | test sintetici statici (radianza, gamma dinamica, rumore, EV) verdi; forcella su cavalletto unita da CLI | 2 |
| **F3** Allineamento | crate `align`: piramide, coarse NCC, ECC IC (traslazione → omografia), warp bicubico, copertura, ritaglio automatico | test sintetici dell'allineamento verdi; forcella a mano libera senza doppi contorni a 100% | 3 |
| **F4** Fantasmi | `ghost.rs`: modello del rumore, z-score, morfologia, componenti, sorgente per regione, sfumatura, maschera in PNG da CLI | test del disco (IoU, un solo blob) e della scena statica verdi; i 4 livelli si distinguono sulla forcella reale con movimento | 2 |
| **F5** App | menu Foto, `merge_ui.rs` (sessione, anteprima, overlay fantasmi, avanzamento, annulla), gestione errori, `LUMEN_SCRIPT`, docs | flusso completo da filmstrip a nuovo DNG aperto, provato con script e screenshot; tutti i casi di §7.4 coperti da test o script | 3 |
| **F6** Verifica reale e rifinitura | forcelle reali, confronto con l'unione di Lightroom, tuning delle soglie, prestazioni, bande se servono | metriche di §8.2 rispettate su 3 × 24 MP; il DNG di Lumen si sviluppa in Lightroom in modo coerente | 1–2 |
| *Dopo* | demosaic RCD prima dell'unione; `align::features` per i panorami; similitudine + gradiente per il focus stacking | — | — |

Totale ≈ **16–18 unità**. F0 (3–4) coincide con "Luci/Ombre locali" e con le fondamenta della fase A di `plan/FILTRI.md`: la fase A, dopo, aggiunge solo Texture/Chiarezza edge-aware e Rimuovi foschia su `pipeline::edge`.

F1 e F3 sono indipendenti e si possono fare in parallelo (sessioni diverse, file diversi). F0 tocca la pipeline e va dopo il merge di `masks`.

---

## 10. Rischi

1. **Compatibilità del DNG con Lightroom** (tag mancanti o interpretati diversamente, scala/BaselineExposure diversi da quelli di Adobe): mitigazione → round-trip con rawler, `dng_validate`, confronto con un DNG HDR di Lightroom, verifica dell'utente già in F1.
2. **Demosaic bilineare cotto nel DNG**: morbidezza e falsi colori permanenti nel file unito. Mitigazione → fase RCD; intanto lo si documenta.
3. **Taratura delle Luci/Ombre locali**: senza export di Lightroom a un cursore alla volta si può solo "fare bene", non "fare come Lightroom".
4. **Allineamento**: scene con poca texture (cielo, muri lisci), parallasse forte, rolling shutter. Mitigazione → fallback a modelli più semplici, avvisi, rimozione fantasmi.
5. **Memoria** con sensori da 45–60 MP e 9 scatti, soprattutto su Windows con poca RAM: mitigazione → passo a bande.
6. **ECC con esposizioni molto diverse** (±3 EV o più): poca sovrapposizione valida fra estremi. Mitigazione → allineare ogni scatto al vicino in esposizione e comporre le trasformazioni fino al riferimento.
7. **rawler**: per i float potrebbe riportare un bianco sbagliato; il writer è legato a 0.8 (API interne come `DngWriter::dng` potrebbero cambiare). Mitigazione → test di round-trip che si rompono subito, versione bloccata.
8. **Prestazioni del tonemap locale** sulla preview durante il drag: mitigazione → coefficienti a bassa risoluzione e cache della base quando cambia solo il cursore (la base dipende solo da esposizione e WB).

---

## 11. Domande aperte per l'utente

1. **Lightroom per i riferimenti**: puoi unire in HDR una forcella con Lightroom Classic o desktop (la versione iOS non ha "Unisci HDR") e fare export con un cursore alla volta (Luci, Ombre)? Sono il riferimento per F0 e F6, e il DNG di Lightroom serve a copiare tag e scala.
2. **Forcelle di prova**: preferisci scattarne qualcuna col GX80 (consigliato) o vuoi che ne cerchi e scarichi da PlayRaw/HDR+? E posso scaricare l'Adobe DNG SDK per `dng_validate`? (Ogni download solo dopo il tuo ok.)
3. **Formato**: va bene il DNG half-float compresso (come Lightroom) come unica uscita, con l'f32 non compresso solo per debug?
4. **Forcelle JPEG**: escluse nella prima versione, d'accordo?
5. **Ritaglio automatico**: attivo o spento di default? (Si può sempre cambiare dopo: è un normale ritaglio `crs:`.)
6. **Demosaic migliore (RCD)** prima dell'HDR, dopo, o mai?
7. **Memoria**: qual è la fotocamera con più megapixel che usi, e quanta RAM ha il PC Windows? Serve per decidere subito se il passo a bande è necessario.
8. **Menu**: va bene un nuovo menu "Foto" (come Lightroom) con ⌃H / Ctrl+H?
