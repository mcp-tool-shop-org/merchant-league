<p align="center">
  <a href="README.ja.md">日本語</a> | <a href="README.zh.md">中文</a> | <a href="README.es.md">Español</a> | <a href="README.fr.md">Français</a> | <a href="README.hi.md">हिन्दी</a> | <a href="README.md">English</a> | <a href="README.pt-BR.md">Português (BR)</a>
</p>

<p align="center">
  <img src="https://raw.githubusercontent.com/mcp-tool-shop-org/brand/main/logos/merchant-league/readme.png" width="400" alt="Merchant League">
</p>

<p align="center">
  <a href="https://github.com/mcp-tool-shop-org/merchant-league/actions/workflows/ci.yml"><img src="https://github.com/mcp-tool-shop-org/merchant-league/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://codecov.io/gh/mcp-tool-shop-org/merchant-league"><img src="https://codecov.io/gh/mcp-tool-shop-org/merchant-league/graph/badge.svg" alt="Coverage"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
  <a href="https://mcp-tool-shop-org.github.io/merchant-league/"><img src="https://img.shields.io/badge/landing-page-2ea44f.svg" alt="Landing Page"></a>
</p>

Un gioco di strategia a turni, che combina elementi di commercio e politica, per quattro-sei giocatori, ambientato sulla **Testnet** di XRP Ledger. I giocatori possono essere persone o intelligenze artificiali (IA), che giocano allo stesso tavolo e seguono le stesse regole.

**Stato: prototipo, in fase di sviluppo attivo.** La modalità **Club offline** in `league-tui` è giocabile a partire dal codice sorgente su un terminale condiviso (`4–6` giocatore umano e `ClubBot` giocatori IA, tramite la lobby, fino alla classifica di fine stagione e all'esportazione delle partite, con `NO_COLOR` glifi e `--screen-reader` elementi). La **Modalità di valutazione automatica** (`league-eval`, `league-scorer`, `league-relay`) esegue `talk` e `--communication silent` scenari, con parametri predefiniti, 4 configurazioni di tipo "quadrato latino" (`seed-block`), valutazione delle decisioni verificata tramite checkpoint in modalità "blind", e inferenza con raggruppamento dei dati (`report`) (il CI utilizza solo trasporti simulati, senza chiamate al modello). Le **Fasi del gioco 0-4** sono implementate e testate in tempo reale sulla XRPL Testnet pubblica (`network_id = 1`, `rippled 3.5.0-rc6`): `league-steward` binario del daemon (`serve`, `preflight`, `status`, `cleanup`, `healthcheck`, `GET /v1/healthz`), failover della Testnet su più endpoint, `BatchV1_1` + `Clawback` clearing, `MemoData` firewall, ancoraggio del consenso in tempo reale su più relay (BLS12-381 `drand quicknet`), server protetto (`hyper 1.12`) con autenticazione di lettura (Ed25519) e accesso remoto sicuro (SSRF-safe) (`--join`), WAL (Write-Ahead Logging) a singolo scrittore (SQLite), orologi di turno ancorati al ledger, e riconciliazione di crash in 5 fasi, mirror dell'Archivista e ripristino con 3 fasi di Phoenix, scheda "Diplomatic Desk", visualizzatore verificato sul ledger, esportazione facoltativa di trascrizioni anonimizzate, e `deploy/vps/` VPS Linux + Caddy 2 Auto-TLS + `systemd` + pacchetto di backup WAL online. La prossima fase è l'implementazione del Playtest 1 sul VPS live. Le versioni contrassegnate sono prototipi disponibili solo come codice sorgente (`publish = false`), senza binari pubblicati né immagini di container pubblicate. Solo Testnet: niente denaro reale e nessun percorso verso la Mainnet.

## Il gioco

- **Un anello di mercanti.** Ogni giocatore produce le proprie materie prime e ha bisogno di beni dagli altri giocatori per coprire le spese, gestire le proprie attività e fornire beni per progetti condivisi. Nessuno può prosperare da solo, e nemmeno un piccolo gruppo.
- **Turni simultanei.** Ogni turno è suddiviso in tre fasi. I giocatori parlano e commerciano nel mercato aperto; quindi, ogni giocatore inserisce segretamente i propri ordini; infine, gli ordini di ogni giocatore vengono elaborati contemporaneamente, secondo le stesse regole per tutti.
- **Politica.** I consigli stabiliscono le tariffe, i cartelli possono aprire mercati privati e le concessioni (charter) ruotano tra i posti durante la stagione.
- **Una stagione di 24-32 turni.** Gli eventi imprevisti (un blocco delle forniture, una sospensione delle tariffe, un aumento della domanda o un picco di deterioramento) vengono annunciati pubblicamente un turno prima che si verifichino, e il turno finale viene estratto a sorte, in modo che nessuno possa pianificare una mossa finale perfetta.
- **Punteggio.** Un giocatore ottiene un punteggio in base al proprio patrimonio netto alla fine della stagione, più una carta obiettivo segreta distribuita all'inizio. Ogni giocatore ha un motivo per continuare a giocare fino all'ultimo turno.
- **Tavoli controllati.** Ogni tavolo viene generato da un seme e controllato prima di essere utilizzato. Il valore iniziale di ogni giocatore deve rientrare nel 3% della media del tavolo e nel 7% della media quando il valore di un giocatore è determinato in base a ciò che aggiunge a ogni gruppo di giocatori.

Il design completo è disponibile qui: [`docs/design-v2.md`](docs/design-v2.md).

## Due modalità di gioco

| Modalità | Dove viene eseguito | A chi è rivolto |
| --- | --- | --- |
| **Modalità Gioco** | la XRPL Testnet pubblica, con circa due turni al giorno | persone, da sole o con giocatori IA |
| **Modalità di addestramento e valutazione** | un nodo `xrpld` autonomo privato in un container Docker locale, che chiude i ledger in millisecondi | Giocatori IA: addestramento, benchmark e replay |

Entrambe le modalità condividono un unico motore di regole. Una partita viene riprodotta esattamente a partire dal suo seme e dal suo log.

## Cosa viene sviluppato

| Crate | Cosa fa |
| --- | --- |
| `league-core` | Il motore di regole: fasi del turno, contratti, punteggio, chiusura della stagione, riproduzione esatta, verifica offline (`drand quicknet` BLS12-381), predicati di stato e host di sessione isolati (`ClubHost` / `EvalHost`) |
| `league-error` | Rappresentazione strutturata degli errori condivisa e strumento per la rimozione di credenziali/dati sensibili da testi `#![no_std]`. |
| `league-seat-types` | `#![no_std]` osservazioni sicure per i giocatori, DTO di anteprima, intenzioni del turno e modelli di visualizzazione dello schermo del terminale |
| `league-seat-ui` | `#![no_std]` Modalità Club e lobby del gioco remoto, compositore, Diplomatic Desk, visualizzatore del ledger, accessibilità (`NO_COLOR`, `--screen-reader`), rivelazione e renderer di fine stagione |
| `league-gen` | Il generatore di tavoli, con i suoi controlli di equità, glossario di materie prime e pool di semi |
| `league-ledger` | Il client XRPL Testnet con failover RPC su più endpoint e verifica di 8 modifiche. Rifiuta qualsiasi rete che non sia la Testnet (`network_id = 1`) |
| `league-standalone` | L'ambiente autonomo `xrpld` per la modalità di addestramento e la qualificazione della modalità di gioco, in un container con risorse limitate e configurazione fissa |
| `league-steward` | Daemon del gestore della modalità di gioco in produzione (file binario `league-steward`: `serve`, `preflight`, `status`, `cleanup`, `healthcheck`), pulizia `BatchV1_1` + `Clawback`, `DelegateSet` Standing Regent, `MemoData` firewall, ancoraggio del consenso attivo `drand quicknet`, server `hyper 1.12` + Ed25519 con autenticazione di lettura rafforzata (`/v1/healthz`), WAL a scrittore singolo SQLite + riconciliatore di crash a 5 fasi, mirror dell’Archivista, ripristino a 3 fasi con Phoenix e pulizia delle riserve a 3 fasi. |
| `league-season` | Le date di reset annunciate della Testnet e il rilevamento del wipe che attiva il ripristino di Phoenix |
| `league-relay` | Il relay HTTP automatizzato per i giocatori IA (`local` compatibile con OpenAI e `openrouter`), Ed25519 relay "whisper" con `IntentHeader` tipizzati, `--join` relay remoti per i giocatori IA sicuri contro SSRF (HTTPS/loopback), filtri rigorosi per token/scrubber, `eval_mode` e bracci `--preview-tool <off\|control\|on>` |
| `league-eval` | L'ambiente di valutazione (`play`, `branch`, `select` su `talk` e `--communication silent` condizioni, più `"ClubBot"`, `"random-legal"`, `"always-defect"` e `"tit-for-tat"` parametri predefiniti), generatore di 4 configurazioni di tipo "quadrato latino" (`seed-block`), applicazione di wrapper per i giocatori, `--serving-manifest` controlli di avvio e registrazione dell'input di rimpianto per decisione, più `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join` e raggruppamento dei dati (`report`) |
| `league-scorer` | Lo scorer di decisioni deterministico e "blind" per la modalità di valutazione (`candidates`, `score`); non dipende da `league-eval` o `league-relay` |
| `league-tui` | Il client del terminale: modalità Club offline (lobby, turni in quattro zone, Privacy Curtain con PIN opzionali, pass temporizzati, salvataggio/ripresa a metà turno, esportazione delle partite) più modalità di gioco remota (`--join`, Diplomatic Desk, visualizzatore verificato sul ledger, `.league/` Ed25519 keystore, `SeasonMode`/`LiveClub` preset, esportazione facoltativa di trascrizioni anonimizzate) |

## Gioca una stagione

La modalità Club offline esegue una stagione hot-seat completa di `24..=32` turni sul tuo terminale (`4–6` posti umani o `ClubBot` su una singola macchina):

```bash
cargo run -p league-tui --locked -- --save-dir ./saves
```

- **Configurazione della lobby:** Scegli il numero di posti (`4–6`, `Left`/`Right`), alterna ogni posto tra `Human` e `ClubBot` (`Space`), inserisci un seme `SeedPool::Dev` in chiaro in `0..=9999` (i semi di test riservati e gli altri pool di semi vengono rifiutati per nome), scegli il tempo per turno (`180–300 s`, `210 s` predefinito, oppure `Untimed` con `Space`) e attiva o disattiva i PIN a 4 cifre del sipario, propri del tavolo. Premi `Enter` su **Start Club Mode Table**. Avviare mentre in `--save-dir` esiste un `club-*.seal` non concluso viene rifiutato (`UNFINISHED_SEASON_EXISTS`); dopo l’esportazione, il tavolo successivo riceve il primo ID di tavolo libero senza sovrascrivere i salvataggi precedenti. Le opzioni da riga di comando (`--turn-clock`, `--untimed`, `--pins`) prevalgono sulle scelte in conflitto della lobby e del `.seal` salvato (`league-tui --help` descrive l’ordine di precedenza; passare le cifre del PIN con `--pin` da riga di comando viene rifiutato).
- **Tasti del turno:** `1`/`2`/`3`/`Tab`/`BackTab` passano da una scheda abilitata del compositore all’altra (`4: Diplomatic Desk (Disabled)` resta disabilitata); `F6` sposta il focus tra il registro pubblico, le schede del compositore e il caveau privato; `[`/`]` scorrono i tipi di azione o le sezioni del pacchetto di ordini; `Up`/`Down`/`PageUp`/`PageDown`/`Home` selezionano o scorrono; `Left`/`Right`/`+`/`-`/`Space` regolano i campi; `e` modifica le sostituzioni a testo libero; `n` modifica le note personali del caveau privato; `Enter` invia un’azione, prepara una sezione del pacchetto o esegue la sandbox What-If di `p`; `Del`/`Backspace`/`X` cancellano gli ordini preparati; `c` alterna i nomi delle merci della gilda e i codici a 3 lettere (`[CRED]`, `[TMB]`); `d` espande o comprime il riepilogo deterministico **Previously This Season** costruito dai `PublicSweepReceipt`; `r`/`F2` apre la finestra della Cronaca dello sweep; `Ctrl+l`/`Ctrl+L` blocca il tuo passaggio e apre il sipario della privacy; `q`/`Esc`/`Ctrl+c` escono in modo pulito.
- **Accessibilità e chiarezza alla ripresa:** `league-tui` rispetta `NO_COLOR` (`https://no-color.org/`, variabile d'ambiente non vuota) e `--no-color`, affianca agli stati distinti dal colore (badge di blocco del mercato, stati di prontezza/PIN del sipario, traiettorie What-If di `CRED`/debito/patrimonio, indicatori `PBRS`/custodia del riepilogo di ripresa, banner di rifiuto e premi dei mandati) i glifi `▲` / `▼` / `=`, offre `--screen-reader` per una vista di turno lineare in testo semplice senza bordi (incluse le schermate Sipario, Standby, Lobby e Fine stagione, mantenendo i tag di modalità `EDIT DRAFT` / `EDIT NOTES` e seguendo lo scorrimento della selezione), espande automaticamente il riepilogo **Previously This Season** alla ripresa di sessioni multi-turno (`[d]` commuta) e annota `EndOfSeasonTab::Mandates` con la provenienza deterministica del numero di turno (`T<n>`).
- **Sipario della privacy, tempo morto e PIN:** Ogni passaggio di mano, ogni timeout e ogni ripresa a stagione in corso apre un sipario della privacy pubblico (che cancella sul posto lo schermo alternativo con `CSI 2 J`, mai con `CSI 3 J`, che svuoterebbe la cronologia di scorrimento), scarta l’input in coda e impone un tempo morto di input di `400 ms` sia all’apertura sia al sollevamento (il tempo morto del sollevamento non conta sull’orologio del posto che arriva). Premi `Space` e poi `Enter` per sollevarlo; se i PIN sono attivi, digita il tuo PIN mascherato a 4 cifre (inserito solo dietro il sipario: il 1° turno lo imposta, i passaggi successivi lo verificano, i tentativi sbagliati non producono alcuna vista del posto e 3 errori riportano il sipario allo stato non armato).
- **Orologio:** I turni a tempo dividono ogni budget in `75%` per il sotto-passaggio A e `25%` per il sotto-passaggio B tra tutti gli `H` posti umani (`floor(0.75 * B / H)` s e `floor(0.25 * B / H)` s). Bloccare in anticipo fa avanzare subito; i timeout per inattività nel sotto-passaggio B si risolvono con la dottrina di riserva del Reggente permanente.
- **Salvataggio e ripresa:** Con `--save-dir <DIR>`, l’host salva automaticamente in modo atomico a ogni sipario, al primo impegno del PIN e allo sweep che lascia `TalkAndMarket`. Lo stato pubblico viene salvato in `club-<id>.save.json`; i mandati nascosti, i sali, le prove VRF derivate in anticipo, le note, i pacchetti non impegnati e i PIN restano solo in `club-<id>.seal`. Riprendi quando vuoi con `cargo run -p league-tui --locked -- --resume ./saves/club-1.save.json` (oppure `--resume ./saves`, che seleziona il tavolo del `.seal` attivo): una ripresa a stagione in corso arriva sempre dietro il sipario del posto umano attivo con un nuovo orologio del passaggio (facendo prima avanzare eventuali cursori `ClubBot` precedenti), mentre una ripresa a stagione finita arriva direttamente sulla schermata pubblica di rivelazione `Session Standby` (`AwaitingMandateReveal`) o sulle schede di fine stagione `Completed`, così puoi riprovare l’esportazione del replay. Passare `--resume` insieme a un `--save-dir` diverso viene rifiutato quando quella directory contiene un altro file `club-*.seal` (`UNFINISHED_SEASON_EXISTS`, con qualsiasi ID di tavolo) oppure contiene `club-<id>.save.json`, `.seal` o `.replay.json` dello stesso ID di tavolo (`SEASON_SAVE_EXISTS`, tranne quando si riprende una stagione conclusa il cui `club-<id>.replay.json` regolare, identico byte per byte, è già in quella directory senza un `.save.json` o un `.seal` in conflitto, così che un nuovo tentativo di esportazione dopo una cancellazione fallita del `.seal` di origine vada avanti); una directory che contiene solo una stagione conclusa ed esportata con un altro ID di tavolo viene accettata senza sovrascrivere nulla. Indicare un `--save-dir` mancante o vuoto lo crea se serve durante l’esportazione, e il `.seal` ripreso viene comunque cancellato se l’esportazione riesce. Una ripresa a stagione in corso in un altro `--save-dir` prosegue lì la stagione e lascia al loro posto il `club-<id>.save.json` e il `.seal` della directory originale. Esportare il replay nella stessa sessione cancella anche il `.seal` originale; se invece esci e riprendi più tardi dalla nuova directory, il `.seal` originale resta, contiene ancora i valori privati di quella stagione e fa sì che la lobby della directory originale continui a rifiutare una nuova stagione (`UNFINISHED_SEASON_EXISTS`). Elimina quella copia rimasta solo dopo essere uscito e quando la stagione è salvata nella nuova directory. A parte quella copia rimasta, tieni il `club-<id>.save.json`, il `.seal` e il `.replay.json` di ogni stagione con i nomi e nella directory che `league-tui` ha dato loro; per spostare una stagione altrove, riprendila con `--save-dir <EMPTY_DIR>` invece di rinominare o spostare i file a mano.
- **Fine stagione ed esportazione del replay:** Dopo che la campana di chiusura ha chiuso `TalkAndMarket`, avanza nella fase pubblica di attesa e rivelazione dei mandati (`Enter`/`Space` per ogni posto, nessun mandato mostrato prima) fino alla schermata di fine stagione con quattro schede (`1: Scoreboard`, `2: Mandates`, `3: Metrics & Marks`, `4: Replay Export`). Nella scheda 4, premi `e` o `Enter` per scrivere e verificare `club-<id>.replay.json` e cancellare il file privato `.seal` (se il replay di un’altra stagione occupa già quel percorso di destinazione, l’esportazione viene rifiutata con `REPLAY_TARGET_EXISTS` senza sovrascriverlo; se l’esportazione non riesce, il `.seal` resta su disco così puoi riprovare).

## Compila dal codice sorgente

Hai bisogno di [Rust](https://rustup.rs/). Il toolchain con versione fissa (1.100.0) si installa automaticamente da `rust-toolchain.toml` alla prima compilazione.

```bash
git clone https://github.com/mcp-tool-shop-org/merchant-league.git
cd merchant-league
cargo test --workspace --locked
```

Il CI esegue build e test su Linux, e l'ambiente di sviluppo è su Windows. Altre piattaforme non sono state testate.

Docker è necessario per compilare ed eseguire l'immagine del container della modalità Club locale o per eseguire l'ambiente autonomo `xrpld` e le suite di integrazione dello Steward (i test Docker live vengono saltati a meno che non vengano richiesti):

```bash
LEAGUE_XRPLD_LIVE=smoke cargo test -p league-standalone --test standalone_live --locked
LEAGUE_XRPLD_LIVE=full cargo test -p league-standalone -p league-steward --locked -- --test-threads=1
```

Per verificare la prontezza della XRPL Testnet pubblica (`network_id = 1`) e i `drand quicknet` relay prima di ospitare una partita in modalità di gioco dietro Caddy 2 Auto-TLS (la guida completa è disponibile in [`docs/vps-deployment.md`](docs/vps-deployment.md)):

```bash
cargo run -p league-steward --bin league-steward --locked -- preflight
```

`bash scripts/verify.sh` esegue i controlli che esegue il CI, ad eccezione dell'ambiente Docker autonomo e del controllo della mappa di Atlas. La copertura, `cargo audit`, la compilazione del sito e il test di "smoke" del container della modalità Club vengono eseguiti solo quando `cargo-llvm-cov`, `cargo-audit`, `npm` e Linux `docker` (con POSIX `python3` `pty`/`fcntl`/`termios`) sono disponibili, e lo script indica eventuali controlli saltati.

## Esegui la modalità Club in Docker (compilazione locale)

L'immagine del container della modalità Club (`league-tui`) non è ancora pubblicata in nessun registro di container; il processo multi-fase `Dockerfile` viene compilato localmente e verificato dal test di "smoke" offline del CI (`scripts/smoke-container.sh`, nessuna pubblicazione nel registro).

```bash
docker build -t merchant-league:local .
mkdir -p saves
docker run --rm -it --network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves" merchant-league:local
```

Su Windows con Docker Desktop, in PowerShell:

```powershell
docker build -t merchant-league:local .
mkdir saves
docker run --rm -it --network=none -v "${PWD}/saves:/saves" merchant-league:local
```

- **Salvataggi e mount:** Con Docker Engine su Linux, l’utente predefinito dell’immagine, `65532:65532`, non può scrivere in una directory dell’host di proprietà del tuo account (o creata da `root` perché mancava un percorso `-v`), quindi creare prima `./saves` e passare `--user "$(id -u):$(id -g)"` lascia i salvataggi di proprietà del tuo utente non root, senza `chmod 777` né root. In alternativa, usa un volume Docker con nome (`docker run --rm -it --network=none -v merchant-league-saves:/saves merchant-league:local`, senza `--user`), che eredita la directory `/saves` dell’immagine, di proprietà di `65532:65532`. Su Docker Desktop (macOS e Windows) i permessi dei bind mount sono virtualizzati attraverso la macchina virtuale, quindi il comando PowerShell qui sopra, e lo stesso bind mount su macOS, funzionano senza `--user`, mentre le shell Linux di WSL 2 possono eseguire il comando Linux `--user` qui sopra. Con Docker Engine rootless gli ID utente del container sono mappati diversamente (dentro il container i tuoi file risultano di `root`, e ogni altro ID è mappato su un ID subordinato), quindi il comando `--user` qui sopra non dà al container il tuo account; lì usa il volume con nome. Docker Desktop per Linux esegue il motore in una macchina virtuale e condivide le cartelle con essa con un proprio meccanismo; se lì il bind mount non riesce a salvare, usa anche in quel caso il volume con nome. Non abbiamo testato Docker Engine rootless, Docker Desktop per Linux né macOS.
- **Terminale interattivo richiesto:** passa `-it` per giocare in modo interattivo. L’avvio senza un TTY collegato termina con codice di uscita `1`, il codice `TTY_REQUIRED` e il relativo suggerimento `docker run --rm -it <image>`; `--help` e `--version` terminano con codice di uscita `0` senza un TTY.
- **Cosa contiene l’immagine:** Costruita da `rust:1.100.0-bookworm` fissata per digest (`@sha256:`) su `gcr.io/distroless/cc-debian12:nonroot` fissata per digest (`@sha256:`), con utente predefinito non root `65532:65532` in `WORKDIR /saves`. Su quella base distroless fissata (che non contiene né shell né gestore di pacchetti), la build aggiunge solo `/usr/local/bin/league-tui`, `/usr/share/doc/merchant-league/LICENSE` e una directory `/saves` vuota di proprietà di `65532:65532`: nessuna toolchain, nessun file sorgente e nessuna chiamata di rete (`--network=none`).

## Sicurezza e dati

- **Cosa interessa.** In modalità Club offline (`league-tui`), `--save-dir` scrive metadati pubblici `club-<id>.save.json`, metadati privati per ogni giocatore `club-<id>.seal` (cancellati dopo l'esportazione riuscita della partita), metadati verificati `club-<id>.replay.json` e metadati opzionali `--log-file` (senza mai registrare PIN, note del Vault, mandati, ordini in sospeso o chiavi di commit, e senza divulgare credenziali API/XRPL e chiavi JSON sigillate in tutti e quattro i livelli di registro) sulla propria macchina, senza effettuare alcuna chiamata di rete. In modalità Gioco (`league-tui --join` / `league-relay --join`), le chiavi di sessione di un giocatore rimangono sulla propria macchina nella cartella `.league/`, ignorata da Git, all'interno di `--save-dir` (su Windows, posizionare `--save-dir` all'interno di una cartella di proprietà dell'utente perché `.league/` eredita le autorizzazioni NTFS della cartella padre), ogni richiesta privata per ogni giocatore `GET` e `POST` viene convalidata con Ed25519-signed, con una tolleranza di `±60s` per lo sfasamento dell'ora e controlli del nonce di riproduzione, `--join` limita l'accesso DNS e blocca gli indirizzi privati/link-local SSRF non in loopback e l'esportazione della trascrizione rimane disattivata a meno che non venga esplicitamente richiesta. Su un host VPS in modalità Gioco, `league-steward` si lega al loopback (`127.0.0.1` / `::1`) solo tramite Caddy 2 Auto-TLS, memorizza lo stato persistente SQLite WAL + Archivist in `--data-dir` (senza seed), rifiuta `--keyring-file` o `--treasury-file` all'interno di `--data-dir` o in qualsiasi repository Git (scrivendo i file seed `0600` esclusivamente in `/etc/merchant-league/`) e isola le esecuzioni orarie `sqlite3 .backup` tramite `InaccessiblePaths=/etc/merchant-league`. Il relay di test su carta legge la sua chiave OpenRouter solo dalla variabile d'ambiente `OPENROUTER_API_KEY` e non effettua alcuna chiamata OpenRouter senza `--live` e un limite di credito. Le sue sedi locali rifiutano qualsiasi chiave API, raggiungono solo un indirizzo loopback o un indirizzo VM che si consente con `--allow-vm-host` e richiedono un limite di secondi di GPU. Mantiene le sue trascrizioni nella cartella del gioco fornita.
- **Cosa non interessa.** Nessun denaro reale, nessuna Mainnet e nulla al di fuori delle cartelle sopra indicate. Non c'è **telemetria**: nulla viene inviato da nessuna parte, tranne le chiamate necessarie a una modalità (la Testnet, un beacon di casualità pubblico e, per il relay, OpenRouter o i server del modello locali che si consentono).
- **Autorizzazioni.** Accesso alla rete pubblica XRPL Testnet e ai relay `drand quicknet` in modalità Gioco (con Caddy 2 che termina le connessioni pubbliche `:80`/`:443` su un VPS, mentre `league-steward` rimane solo in loopback). Docker con `--network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves"` (o volume denominato `-v merchant-league-saves:/saves`) quando si esegue il container della modalità Club locale (interagendo solo con `/saves`), oppure Docker con la sua porta collegata solo a `127.0.0.1` per l'ambiente autonomo.
- **Misure di sicurezza.** Ogni connessione alla Testnet deve segnalare l'ID di rete della Testnet. Un controllo CI fallisce su qualsiasi nome host Mainnet scritto nel repository al di fuori del codice fornito e un secondo controllo fallisce su qualsiasi copia che presenti il gioco come fonte di reddito. La revisione copre ciò che un elenco di parole non può vedere.

Consultare [`SECURITY.md`](SECURITY.md) per il modello di minaccia e per sapere come segnalare una vulnerabilità.

## Documentazione

- [Manuale](https://mcp-tool-shop-org.github.io/merchant-league/handbook/)
- [Progetto v2](docs/design-v2.md): le regole, l'economia e le due modalità
- [Protocollo della modalità Gioco](docs/game-mode-protocol.md): Steward `BatchV1_1` + `Clawback` clearing, `MemoData` firewall, Ed25519 messaggi privati e sessioni remote `--join`
- [Distribuzione VPS](docs/vps-deployment.md): hosting `league-steward` dietro Caddy 2 Auto-TLS, `systemd` rafforzato e backup WAL online SQLite
- [Progetto della modalità Club](docs/club-mode-design.md): architettura TUI offline per partite in locale, Privacy Curtain e contratto di salvataggio/ripresa
- [Ambiente di valutazione](docs/eval-harness.md) e [Valutatore delle decisioni](docs/decision-scorer.md): benchmark AI con struttura fissa, `seed-block`, valutazione alla cieca e `report`
- [Ambiente autonomo `xrpld`](docs/standalone-xrpld.md)
- [Test su carta](docs/paper-test.md): le prime sessioni di test, giocate su carta con giocatori AI
- [Ricevute](docs/receipts/): controlli live sulla Testnet. La Testnet viene periodicamente cancellata (ad esempio, il reset del 2026-11-25), quindi gli hash delle transazioni più vecchie smettono di essere risolti in seguito; ciò che hanno registrato e i vettori di test rimangono la prova.

## Supporto

Questo è un prototipo in fase di progettazione attiva. Segnalazioni di problemi e idee sono benvenute sul [tracker dei problemi](https://github.com/mcp-tool-shop-org/merchant-league/issues). Le versioni con tag sono prototipi di solo codice sorgente, senza garanzie di supporto. Consulta il [REGISTRO DELLE MODIFICHE](CHANGELOG.md) per i progressi.

## Licenza

[MIT](LICENSE).

---

<p align="center">Built by <a href="https://mcp-tool-shop.github.io/">MCP Tool Shop</a></p>
