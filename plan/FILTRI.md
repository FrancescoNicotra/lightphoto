# Lumen: debolezze strutturali e piano dei filtri

Riscritto il 12 novembre 2026. Sostituisce la versione precedente di questo file. Il piano HDR resta in `plan/HDR.md`; qui cambia solo l'ordine in cui conviene farlo.

Legenda delle fonti: **[misurato]** = verificato oggi con un comando; **[letto]** = visto nel codice o nei resoconti delle sessioni; **[giudizio]** = valutazione mia, non misurata.

## 1. Stato

- `main` (`f688369`, su GitHub): M1–M4, taratura contro Lightroom, app con preset, ritaglio, prima/dopo, maschere fase 1 (sfumature e pennello), HDR F1–F4 (cattura lineare, DNG float, allineamento, unione, rimozione fantasmi, `lumen-cli hdr`). 182 test, clippy pulito. **[misurato]**
- Branch `detail`, **non committato**: il nucleo della fase B (riduzione rumore wavelet con Wiener locale, nitidezza con deconvoluzione e maschera, nuove chiavi XMP). 195 test, clippy pulito. Dettagli e limiti al §4. **[misurato]**
- Non fatto: HDR F0 (Luci/Ombre locali) e F5 (HDR nell'app), F6 (forcelle reali).

## 2. Debolezze strutturali

Ordinate per quanto bloccano il resto, non per gravità estetica.

### 2.1 Architettura della pipeline

**S1. Nessuna cache degli stadi: ogni movimento di slider rifà tutto.** [letto + misurato]
Il worker dell'app tiene in cache solo i profili Adobe. Ogni render riparte dai dati lineari e riesegue riduzione rumore, tono, filtri spaziali e colore. Con il codice della fase B l'anteprima a 2048 px passa da 170 ms a **397 ms**, e lo sviluppo a 16 MP da circa 0,5–0,8 s a **1,3–1,8 s**. L'obiettivo era meno di 100 ms. Ogni nuovo filtro spaziale peggiora la situazione, e muovere l'Esposizione ricalcola una riduzione rumore che non è cambiata.
*Rimedio:* pipeline a stadi con risultati intermedi in cache (lineare → senza rumore → dopo il tono → dopo i filtri spaziali → colore) e invalidazione per gruppo di impostazioni. È il prerequisito di tutti i filtri seguenti e anche di un eventuale porting su GPU.

**S2. Tutta l'immagine in memoria, senza blocchi.** [letto + giudizio]
`Image` è un `Vec<[f32; 3]>`: 12 byte per pixel, cioè circa 190 MB a 16 MP. I filtri allocano piani interi temporanei: la riduzione rumore ne tiene vivi circa nove (stima: ~580 MB di picco a 16 MP). Su una fotocamera da 45–60 MP si arriva a qualche GB. L'export di più foto in parallelo moltiplica il problema.
*Rimedio:* elaborazione a strisce con bordo di sovrapposizione pari al raggio del filtro, riuso dei buffer, un tetto di memoria esplicito.

**S3. Anteprima ed export divergono per costruzione.** [misurato]
L'anteprima viene ridotta *prima* delle curve di tono, l'export *dopo*: la media non commuta con una curva. La differenza sulla media era già 0,013–0,017 prima della fase B; ho dovuto allargare la tolleranza del test da 0,010 a 0,015. In più nitidezza e riduzione rumore agiscono solo vicino al 100%: in un'anteprima ridotta il rumore è già mediato.
*Rimedio:* non eliminabile del tutto (Lightroom ha lo stesso limite e chiede di giudicare il Dettaglio al 100%). Va però reso esplicito nell'app e, per gli strumenti di dettaglio, serve il render 1:1 della zona visibile invece dell'anteprima ridotta.

**S4. Luci/Ombre, Chiarezza, Texture e Foschia sono globali o con aloni.** [letto]
In Adobe sono filtri locali che rispettano i bordi. Finché non lo sono anche da noi, i preset che li usano molto restano lontani e gli HDR non si possono sviluppare bene: è il motivo per cui HDR F0 è un prerequisito.
*Rimedio:* `pipeline::edge` (guided filter e piramidi), una volta sola, per HDR F0 e per la fase A dei filtri.

**S5. Demosaic bilineare, alte luci tagliate, nessuna correzione dell'obiettivo.** [letto + misurato]
Il bilineare è il demosaic più debole: limita la nitidezza e lascia rumore correlato. Le alte luci bruciate vengono portate a bianco senza ricostruzione. Sul RW2 della GX80 l'inquadratura differisce da Lightroom perché non correggiamo la distorsione. Sono tutti limiti a monte: tarare nitidezza e rumore sui RAW prima di sistemarli significa tarare sugli artefatti.
*Rimedio:* demosaic di classe RCD, ricostruzione delle alte luci, correzione dell'obiettivo dai parametri nel file.

**S6. Gestione del colore incompleta.** [letto]
In ingresso i JPEG e TIFF sono trattati come sRGB (il profilo ICC incorporato viene ignorato). In uscita esiste solo sRGB. L'app mostra i byte sRGB senza passare dal profilo dello schermo, quindi sui Mac a gamma ampia i colori a video non sono garantiti. I colori fuori gamma vengono tagliati canale per canale.
*Rimedio:* lettura dell'ICC in ingresso, export anche in Display P3 / Adobe RGB / ProPhoto, schermo gestito.

### 2.2 Fedeltà a Lightroom

**S7. La taratura poggia su una sola immagine e un solo preset.** [misurato]
Otto costanti sono state adattate insieme sullo stesso riferimento (ΔE 2,7–2,8 a 480 px). Alcune possono compensarsi: la saturazione HSL al 13% è sospetta. Nessuno slider è stato tarato da solo.
*Rimedio:* banco di taratura con un export di Lightroom per slider (fattibile gratis sulle JPEG dal telefono).

**S8. Sui RAW non c'è nessun confronto con Lightroom.** [letto]
L'unico riferimento è una JPEG. Il DNG "mobile version" non è disponibile. I profili Adobe che usiamo vengono da un Lightroom senza abbonamento; senza di essi mancano HueSatMap e LookTable.
*Rimedio:* recuperare il DNG oppure una prova a tempo di Lightroom; Adobe DNG Converter come fonte pulita dei profili camera.

**S9. Formati XMP dedotti, non documentati.** [letto]
- Il layout della LookTable è ricavato dalle dimensioni.
- Le maschere sono "verificate solo in parte" (parole della sessione che le ha scritte).
- Il significato dell'angolo di ritaglio è una nostra lettura.
- Le chiavi dei processi precedenti al 2012 (`Exposure`, `Brightness`, `FillLight`, `HighlightRecovery`, `Contrast`, `Shadows`, `Clarity`) **non sono mappate** [misurato con grep]: un preset vecchio viene applicato solo in parte. Da verificare se l'app lo segnala.
*Rimedio:* raccogliere sidecar reali di Lightroom per ogni funzione; mappare o almeno segnalare le chiavi dei processi vecchi.

**S10. Riduzione rumore e nitidezza nuove non sono tarate.** [misurato]
Verificate solo con rumore sintetico. Non c'è un RAW vero ad alti ISO né un riferimento di Lightroom. Il livello di rumore è stimato dall'immagine (niente profili per fotocamera, niente `NoiseProfile` del DNG) e il dominio a radice quadrata ignora il rumore di lettura.

### 2.3 Processo e qualità

**S11. Nessuna integrazione continua, e i test che contano dipendono da file locali.** [misurato]
Non esiste `.github`. I test su immagini reali (7 punti di salto) vengono **saltati in silenzio** se manca `samples/pixls`, che git ignora: su un altro computer restano solo i test sintetici. Windows non è mai stato compilato né provato.
*Rimedio:* GitHub Actions su macOS e Windows; piccoli campioni CC0 versionati (ritagli) così i test reali girano ovunque.

**S12. L'app è verificata da script, non a mano.** [letto]
Maschere e ritaglio dopo il riavvio non sono stati provati a mano. Gli screenshot automatici controllano che l'interfaccia esista, non che sia usabile.

**S13. Più sessioni nella stessa cartella.** [misurato]
13 branch locali e 5 worktree. Il merge di oggi è partito da lavoro non committato sul branch attivo. I piani in `plan/` sono ignorati da git: esistono in una sola copia su questo disco.
*Rimedio:* una sola sessione scrive per cartella; pulizia dei branch uniti; decidere se versionare i piani.

**S14. Moduli troppo grandi.** [misurato]
`crates/app/src/app.rs` ha 1966 righe. Ogni funzione nuova dell'app passa di lì.

**S15. Dipendenze e licenze.** [letto]
`rawler` è LGPL-2.1 collegato staticamente e usiamo suoi moduli interni (API 0.8, non stabile). La tabella ACR3 ha la licenza del DNG SDK. lensfun, se adottato, è CC-BY-SA. Nulla di bloccante oggi, tutto da decidere prima di distribuire.

## 2b. Avanzamento della fase 0 (12 novembre, branch `stage-cache`)

- **0.2 fatto (codice), da misurare nell'app**: cache degli stadi (`pipeline::stages`), tabelle per le curve di gamma e per il color grading. Banco di prova senza profili Adobe: bozza a 1024 px 9 / 14 / 20 ms (colore / nitidezza / tono), anteprima a 2048 px 31 / ~105 / ~130 ms. Nell'app, con macchina carica dalle altre sessioni, i tempi erano 170–380 ms per la bozza: vanno rimisurati a macchina scarica. Sospetto da verificare: HueSatMap e LookTable dei profili Adobe nello stadio del tono (ogni pixel).
- **0.3 in parte**: picco di memoria a 16 MP da 1,05 a 0,53 GB senza strisce (demosaic solo nel ritaglio, campioni RAW letti sul posto, NR colore per canale, export che consuma la foto). 45 MP stimati ~1,5 GB, non misurati. Strisce non fatte.
- 0.1 e 0.4 in corso in due sessioni separate.

## 3. Piano riscritto

Principio: prima ciò che rende misurabile e veloce il resto, poi i filtri. Aggiungere filtri su una pipeline senza cache e senza taratura moltiplica S1, S7 e S10.

### Fase 0: fondamenta (prima di altri filtri)

| # | Cosa | Risolve | Fatto quando |
|---|---|---|---|
| 0.1 | CI su macOS e Windows; campioni CC0 versionati per i test reali | S11 | ogni push compila e prova su entrambi; nessun test reale saltato in CI |
| 0.2 | Cache degli stadi nella pipeline e nel worker | S1 | muovere uno slider di tono con riduzione rumore attiva: < 100 ms a 2048 px, misurato a macchina scarica |
| 0.3 | Elaborazione a strisce e tetto di memoria | S2 | sviluppo di un file da 45 MP sotto 1,5 GB di picco |
| 0.4 | Banco di taratura a slider singolo (`tools/calibrate`) con i riferimenti dal telefono | S7 | ogni slider di Base, HSL e color grading ha il suo riferimento e il suo ΔE |
| 0.5 | Ordine nel repository: branch uniti eliminati, piani versionati o no (decisione), una sessione per cartella | S13 | `git branch` mostra solo i lavori aperti |

### Fase 1: qualità di base dei RAW

Demosaic di classe RCD, ricostruzione delle alte luci, correzione dell'obiettivo dai parametri incorporati (S5). Fatto quando il RW2 della GX80 ha la stessa inquadratura della JPEG della fotocamera e un bordo netto non mostra artefatti a zig-zag.

### Fase 2: tono locale (HDR F0 = fase A dei filtri)

`pipeline::edge`, Luci/Ombre locali, Texture e Chiarezza senza aloni, Rimuovi foschia con il dark channel prior (S4). Poi HDR F5 nell'app. Taratura con il banco della 0.4.

### Fase 3: Dettaglio (ex fase B)

Il nucleo esiste già (§4). Resta da: decidere se tenerlo, collegarlo all'app (anteprima della maschera con Alt, livello di rumore misurato alla decodifica, scelta schermo/carta nell'export), tararlo con riferimenti veri, e soprattutto renderlo sostenibile con la cache della 0.2.

### Fase 4: Colore e compatibilità dei preset

Bianco e nero con mixer dei grigi, Point Color, Rifinisci saturazione, stili della vignettatura, **chiavi dei processi precedenti al 2012** (S9), gestione del colore in ingresso e in uscita (S6).

### Fasi successive

5. Ottica completa (lensfun, aberrazione cromatica, frange). 6. Geometria (Upright). 7. Ritocco. 8. Strumenti IA e GPU, da decidere.

### Cosa cambia rispetto al piano precedente

- La fase B (Dettaglio) **non era il passo giusto adesso**: l'ho iniziata e le misure lo mostrano (S1, S10). Scende al terzo posto.
- Fase 0 nuova: CI, cache, memoria, taratura.
- Demosaic e alte luci salgono da "dopo l'MVP" alla fase 1.
- Le chiavi dei processi vecchi e la gestione del colore entrano nel piano (prima non c'erano).

## 4. Il codice della fase B già scritto (branch `detail`, non committato)

**Cosa fa**
- `pipeline::detail`: riduzione rumore di luminanza e colore sui dati lineari, prima del tono, in dominio a radice quadrata, con scomposizione wavelet e guadagno di Wiener locale; livello di rumore misurato una volta per foto sulle zone più uniformi e scalato per le anteprime.
- Nitidezza: gaussiana vera anche sotto 1,4 px (prima il Raggio 0,5–1,5 non cambiava quasi nulla), soppressione degli aloni a Dettaglio basso, deconvoluzione di Richardson–Lucy verso 100, maschera dei bordi, vista della maschera (`View::SharpenMask`).
- Chiavi XMP `LuminanceNoiseReductionDetail/Contrast`, due slider nel pannello, nitidezza in uscita per schermo/lucida/opaca (solo CLI).

**Misure**
- Foto reale con rumore sintetico noto: PSNR da 28,7 a **31,5 dB**. Con la prima versione (soglie fisse) il guadagno era **zero**: toglieva rumore e trama insieme.
- Confronto con Lightroom sulla JPEG: 2,74 (prima 2,83).
- Costo: vedi S1.

**Cosa manca**
- Nell'app: anteprima della maschera con Alt, livello di rumore passato dal worker (oggi l'anteprima lo misura su una copia ridotta), scelta del supporto nell'export.
- Taratura contro Lightroom e prova su RAW veri ad alti ISO.
- Documentazione (`docs/pipeline.md`, README).

## 5. Decisioni che servono

1. **Codice della fase B:** tenerlo sul branch `detail` (con un commit, senza unirlo a `main`), oppure scartarlo.
2. **Ordine:** approvi la fase 0 prima di altri filtri? In particolare la cache degli stadi (0.2).
3. **Piani:** restano fuori da git o li versioniamo in `docs/`?
4. **Riferimenti di Lightroom:** export a slider singolo dal telefono (gratis, JPEG) e, per i RAW, il DNG originale o una prova a tempo.
5. **IA e GPU:** dentro o fuori dal progetto.
