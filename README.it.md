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

Un gioco di strategia a turni, che combina elementi di commercio e politica, per quattro-sei giocatori, ambientato sulla **Testnet** di XRP Ledger. I giocatori possono essere persone o intelligenze artificiali (AI), che giocano allo stesso tavolo e seguono le stesse regole.

**Stato: prototipo, in fase di sviluppo attivo.** La modalità **Club offline** in `league-tui` è giocabile a partire dal codice sorgente su un terminale condiviso (`4–6` giocatore umano e `ClubBot` giocatori AI, tramite la lobby, fino alla classifica di fine stagione e all'esportazione delle partite, con `NO_COLOR` glifi e `--screen-reader`). La **Modalità di valutazione automatizzata** (`league-eval`, `league-scorer`, `league-relay`) esegue `talk` e `--communication silent` "bracci", con baseline definite tramite script, 4 giocatori in una configurazione a quadrato latino `seed-block` (con `--init-turn0` repliche del ramo 0), valutazione delle decisioni verificata tramite checkpoint e in modalità "blind", e inferenza con raggruppamento di seed `report` (CI utilizza solo trasporti simulati, senza chiamate al modello). Le **Fasi del gioco 0-4** sono state create e testate in tempo reale sulla XRPL Testnet pubblica (`network_id = 1`, `rippled 3.5.0-rc6`): `league-steward` binario del daemon (`serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`, `GET /v1/healthz`), failover della Testnet con più endpoint, `BatchV1_1` + `Clawback` clearing, `MemoData` firewall, ancoraggio del consenso in tempo reale con più relay BLS12-381 `drand quicknet`, server protetto `hyper 1.12` con Ed25519 autenticazione in lettura e accesso remoto sicuro SSRF `--join`, WAL a scrittore singolo SQLite + orologi dei turni ancorati al ledger + riconciliazione in 5 fasi in caso di crash, mirror dell'Archivista + ripristino con 3 ondate di Phoenix, scheda Diplomatic Desk, drawer verificato sul ledger, esportazione facoltativa di trascrizioni anonimizzate e `deploy/vps/` VPS Linux + Caddy 2 Auto-TLS + `systemd` + pacchetto di backup WAL online. La prossima fase è il deployment del Playtest 1 sul VPS live. Le versioni con tag sono prototipi basati esclusivamente sul codice sorgente (`publish = false`), senza binari pubblicati né immagini di container pubblicate. Solo Testnet: niente denaro reale e nessun percorso verso la Mainnet.

## Il gioco

- **Un anello di mercanti.** Ogni giocatore produce le proprie materie prime e ha bisogno di beni dagli altri giocatori per coprire le spese, gestire le proprie attività e fornire beni per progetti condivisi. Nessuno può prosperare da solo, e nemmeno un piccolo gruppo.
- **Turni simultanei.** Ogni turno è suddiviso in tre fasi. I giocatori parlano e commerciano nel mercato aperto; quindi, ogni giocatore inserisce segretamente i propri ordini; infine, gli ordini di ogni giocatore vengono elaborati contemporaneamente, secondo le stesse regole per tutti.
- **Politica.** I consigli stabiliscono le tariffe, i cartelli possono aprire mercati privati e le concessioni (charter) ruotano tra i posti durante la stagione.
- **Una stagione di 24-32 turni.** Gli eventi imprevisti (un blocco delle forniture, una sospensione delle tariffe, un aumento della domanda o un picco di deterioramento) vengono annunciati pubblicamente un turno prima che si verifichino, e il turno finale viene estratto a sorte, in modo che nessuno possa pianificare una mossa finale perfetta.
- **Punteggio.** Un giocatore ottiene un punteggio in base al proprio patrimonio netto alla fine della stagione, più una carta obiettivo segreta distribuita all'inizio. Ogni giocatore ha un motivo per continuare a giocare fino all'ultimo turno.
- **Tavoli controllati.** Ogni tavolo viene generato da un seme e controllato prima di essere utilizzato. Il valore iniziale di ogni giocatore deve rientrare nel 3% della media del tavolo e nel 7% della media quando il valore di un giocatore è determinato in base a ciò che aggiunge a ogni gruppo di giocatori.

Il design completo è disponibile qui: [`docs/design-v2.md`](docs/design-v2.md).

## Due modalità di gioco

| Modalità | Dove viene eseguito | A chi è destinato |
| --- | --- | --- |
| **Game mode** | la XRPL Testnet pubblica, con circa due turni al giorno | persone, da sole o con giocatori AI |
| **Modalità di addestramento e valutazione** | un nodo `xrpld` autonomo privato in un container Docker locale, che chiude i ledger in millisecondi | Giocatori AI: addestramento, benchmark e replay |

Entrambe le modalità condividono un unico motore di regole. Una partita viene riprodotta esattamente a partire dal suo seed e dal suo log.

## Cosa viene creato

| Crate | Cosa fa |
| --- | --- |
| `league-core` | Il motore di regole: fasi del turno, contratti, punteggio, chiusura della stagione, riproduzione esatta, verifica offline BLS12-381 `drand quicknet`, predicati di stato e sessioni isolate `ClubHost` / `EvalHost` |
| `league-error` | Rappresentazione strutturata degli errori condivisa `#![no_std]` e scrubber di testo per credenziali/segreti |
| `league-seat-types` | `#![no_std]` osservazioni sicure per i giocatori, DTO di anteprima, intenzioni del turno e modelli di visualizzazione dello schermo del terminale |
| `league-seat-ui` | `#![no_std]` Modalità Club e lobby del gioco remoto, compositore, Diplomatic Desk, drawer del ledger, accessibilità (`NO_COLOR`, `--screen-reader`), rivelazione e renderer di fine stagione |
| `league-gen` | Il generatore di tavoli, con i suoi controlli di equità, glossario di materie prime e pool di seed |
| `league-ledger` | Il client XRPL Testnet con failover RPC multi-endpoint e verifica di 8 modifiche. Rifiuta qualsiasi rete che non sia la Testnet (`network_id = 1`) |
| `league-standalone` | L'applicazione autonoma `xrpld` per la modalità di addestramento e la qualificazione della modalità di gioco, in un container con risorse limitate e configurazione fissa |
| `league-steward` | Daemon di gestione del gioco in modalità di produzione (`league-steward` binario: `serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`), `BatchV1_1` + `Clawback` clearing, `DelegateSet` Standing Regent, `MemoData` firewall, ancoraggio del consenso in tempo reale con più relay `drand quicknet`, server protetto `hyper 1.12` + Ed25519 con autenticazione in lettura (`/v1/healthz`), WAL a scrittore singolo SQLite + riconciliatore di crash in 5 fasi, mirror dell'Archivista, ripristino con 3 ondate di Phoenix e pulizia delle riserve con 3 ondate |
| `league-season` | Le date di reset annunciate della Testnet e il rilevamento dell'eliminazione che attiva il ripristino di Phoenix |
| `league-relay` | Il relay HTTP automatizzato per i giocatori AI (`local` compatibile con OpenAI e `openrouter`), Ed25519 relay "whisper" con `IntentHeader` tipizzati, `--join` accessi remoti sicuri SSRF tramite HTTPS/loopback per i giocatori AI (con `--export-replay`), filtri rigorosi per token/scrubber, `eval_mode` e bracci `--preview-tool <off\ | control\ | on>` |
| `league-eval` | L'applicazione di valutazione (`play`, `branch`, `select` su `talk` e `--communication silent` condizioni, più `"ClubBot"`, `"random-legal"`, `"always-defect"` e `"tit-for-tat"` baseline), generatore di manifesti per configurazioni a quadrato latino con 4 giocatori (`seed-block`) (`--init-turn0`), applicazione di wrapper per giocatori con configurazione fissa, `--serving-manifest` controlli di avvio e registrazione degli input di rimpianto per decisione, più `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join` e raggruppamento di seed `report` (`--seed-block`) |
| `league-scorer` | Il valutatore di decisioni deterministico e "blind" per la modalità di valutazione (`candidates`, `score`); non dipende da `league-eval` o `league-relay` |
| `league-tui` | Il client del terminale: modalità Club offline (lobby, turni a quattro giocatori, Privacy Curtain con PIN opzionali, pass temporizzati, salvataggio/ripresa a metà turno, esportazione delle partite) più modalità di gioco remota (`--join`, Diplomatic Desk, drawer verificato sul ledger, `.league/` Ed25519 keystore, `SeasonMode`/`LiveClub` preset, esportazione facoltativa di trascrizioni anonimizzate) |

## Gioca una stagione

La modalità Club offline esegue una stagione hot-seat completa di `24..=32` turni sul tuo terminale (`4–6` posti umani o `ClubBot` su una singola macchina):

```bash
cargo run -p league-tui --locked -- --save-dir ./saves
```

- **Configurazione della lobby:** scegli il numero di posti (`4–6`, `Left`/`Right`), attiva o disattiva ogni posto alternando tra `Human` e `ClubBot` (`Space`), inserisci un codice univoco `SeedPool::Dev` nel campo `0..=9999` (i codici di test riservati e altri codici predefiniti vengono rifiutati), scegli un limite di turni (`180–300 s`, `210 s` è l’impostazione predefinita, oppure `Untimed` con `Space`) e attiva i PIN a 4 cifre specifici per ogni tavolo. Premi `Enter` su **Avvia tavolo in modalità Club**. L’avvio di una partita mentre è in corso una partita incompleta `club-*.seal` nel tavolo `--save-dir` viene rifiutato (`UNFINISHED_SEASON_EXISTS`); una volta esportata, il tavolo successivo riceve l’ID del tavolo libero successivo senza sovrascrivere i salvataggi precedenti. Le opzioni da riga di comando (`--turn-clock`, `--untimed`, `--pins`) sovrascrivono le impostazioni contrastanti della lobby e i salvataggi `.seal` (`league-tui --help` ha la precedenza; l’inserimento dei PIN tramite `--pin` nella riga di comando non è consentito).
- **Tasti di scelta rapida:** `1`/`2`/`3`/`Tab`/`BackTab` attiva/disattiva le schede del compositore (`4: Diplomatic Desk (Disabled)` rimane disattivata); `F6` consente di passare da una scheda all’altra tra il registro pubblico, le schede del compositore e il caveau privato; `[`/`]` consente di passare da un tipo di azione all’altro o tra le sezioni di un pacchetto; `Up`/`Down`/`PageUp`/`PageDown`/`Home` seleziona o scorre; `Left`/`Right`/`+`/`-`/`Space` regola i campi; `e` modifica le sostituzioni di testo libero; `n` modifica le note personali del caveau privato; `Enter` invia un’azione, prepara una sezione di un pacchetto o esegue il `p` ambiente di test “What-If”; `Del`/`Backspace`/`X` cancella gli ordini in sospeso; `c` attiva/disattiva l’alternanza tra i nomi completi della gilda e i codici di 3 lettere (`[CRED]`, `[TMB]`); `d` espande o contrae il riepilogo deterministico **“In precedenza in questa stagione”** creato a partire da `PublicSweepReceipt`; `r`/`F2` apre la finestra modale “Sweep Chronicle”; `?`/`F1` apre la finestra modale “Keybindings & Phase Quick-Reference”; `Ctrl+l`/`Ctrl+L` blocca il pass e apre la tenda della privacy; `q`/`Esc`/`Ctrl+c` esce in modo pulito.
- **Accessibilità e chiarezza del riepilogo:** `league-tui` rispetta `NO_COLOR` (`https://no-color.org/`, variabile d’ambiente non vuota) e `--no-color`, associa in modo appropriato stati codificati a colori (badge di blocco del mercato, stati di disponibilità/PIN di Curtain, scenari «What-If» `CRED`/traiettorie di debito/capitale, riepilogo `PBRS`/indicatori di custodia, banner di rifiuto e riconoscimenti), utilizzando `▲` / `▼` / `=` come simboli, offre `--screen-reader` per una visualizzazione lineare e senza bordi in formato testo semplice (inclusi gli schermi di Curtain, Standby, Lobby e Fine stagione, preservando i tag della modalità `EDIT DRAFT` / `EDIT NOTES` e tracciando lo scorrimento della selezione), espande automaticamente il riepilogo **In precedenza in questa stagione** quando si riprendono le sessioni multi-turno (`[d]` attiva/disattiva), e annota `EndOfSeasonTab::Mandates` con informazioni deterministiche sul numero del turno (`T<n>`).
- **Schermo di protezione della privacy, tempo di inattività e PIN:** ogni passaggio di consegne, timeout e ripresa durante la stagione apre uno schermo di protezione della privacy pubblico (cancellando lo schermo alternativo con `CSI 2 J` e non attivando mai la funzione di cancellazione dello storico `CSI 3 J`), svuota gli input in coda e impone un tempo di inattività `400 ms` sia all’apertura che al rilascio (il tempo di inattività al rilascio non viene conteggiato nel tempo di utilizzo del posto). Premere `Space`, quindi `Enter` per rilasciare; se i PIN sono abilitati, digitare il PIN a 4 cifre mascherato (da inserire solo dietro lo schermo: alla prima attivazione viene impostato, nei passaggi successivi viene verificato; tentativi errati comportano l’assenza di dati sul posto e 3 errori ripristinano lo schermo di protezione della privacy non attivo).
- **Timer:** Le rotazioni a tempo suddivide ogni budget `75%` Sub-Pass A / `25%` Sub-Pass B tra tutti i `H` posti a sedere occupati da persone (`floor(0.75 * B / H)` secondi e `floor(0.25 * B / H)` secondi). L’attivazione anticipata viene bloccata immediatamente; i timeout di inattività del Sub-Pass B vengono risolti tramite la procedura di riserva del Standing Regent.
- **Salva e riprendi:** con `--save-dir <DIR>`, l'host salva automaticamente in modo atomico ogni volta che si raggiunge una fase, si effettua il primo commit del PIN e si esegue una scansione, lasciando `TalkAndMarket`. Lo stato pubblico viene salvato in `club-<id>.save.json`; i dati sensibili, i valori di hash, le prove VRF precalcolate, le note, i pacchetti non ancora salvati e i PIN rimangono esclusivamente in `club-<id>.seal`. È possibile riprendere in qualsiasi momento con `cargo run -p league-tui --locked -- --resume ./saves/club-1.save.json` (o `--resume ./saves`, selezionando la tabella `.seal` attiva): quando si riprende durante la stagione, si riparte sempre dalla fase successiva a quella in cui si trova il giocatore, con un nuovo contatore di tempo (prima si fanno avanzare eventuali cursori `ClubBot`), mentre quando si riprende dopo la stagione, si riparte direttamente dalla schermata di visualizzazione pubblica `Session Standby` (`AwaitingMandateReveal`) o dalle schede `Completed` "Fine stagione", in modo da poter riprovare l'esportazione. L'invio di `--resume` insieme a un `--save-dir` diverso viene rifiutato se tale directory contiene un altro file `club-*.seal` (`UNFINISHED_SEASON_EXISTS`, qualsiasi ID di tabella) o contiene altrimenti `club-<id>.save.json`, `.seal` o `.replay.json` per lo stesso ID di tabella (`SEASON_SAVE_EXISTS`, tranne quando si riprende una stagione completata, la cui copia esatta `club-<id>.replay.json` si trova già in quella directory senza conflitti `.save.json` o `.seal`, in modo che un tentativo di esportazione dopo un fallimento nell'eliminazione della sorgente `.seal` vada a buon fine); una directory che contiene solo una stagione completata ed esportata con un ID di tabella diverso viene accettata senza sovrascrivere nulla. Se si specifica una directory `--save-dir` mancante o vuota, questa viene creata, se necessario, durante l'esportazione e la directory `.seal` ripresa viene comunque eliminata in caso di esportazione riuscita. La ripresa di una stagione in un'altra directory `--save-dir` continua la stagione in quella directory e lascia intatti i file `club-<id>.save.json` e `.seal` della directory originale. L'esportazione della registrazione in quella stessa sessione elimina anche il file `.seal` originale; se invece si esce e successivamente si riprende dalla nuova directory, il file `.seal` originale rimane, contenendo ancora i valori privati di quella stagione e mantenendo la lobby della directory originale, che rifiuta una nuova stagione (`UNFINISHED_SEASON_EXISTS`). Eliminare tale copia residua solo dopo aver chiuso l'applicazione e aver salvato la stagione nella nuova directory. A parte questa copia residua, conservare i file `club-<id>.save.json`, `.seal` e `.replay.json` di ciascuna stagione con i nomi e nella directory `league-tui` in cui sono stati salvati; per spostare una stagione in un'altra posizione, riprenderla con `--save-dir <EMPTY_DIR>` anziché rinominare o spostare manualmente i file.
- **Fine stagione ed esportazione della registrazione:** Dopo la chiusura del mercato `TalkAndMarket`, procedi attraverso la fase pubblica di rivelazione dei mandati (`Enter`/`Space` per posto, mostrando inizialmente zero mandati) per arrivare alla schermata finale a quattro schede (`1: Scoreboard`, `2: Mandates`, `3: Metrics & Marks`, `4: Replay Export`). Nella scheda 4, premi `e` o `Enter` per scrivere e verificare `club-<id>.replay.json` ed eliminare il file privato `.seal` (se la registrazione di un’altra stagione occupa già quel percorso di destinazione, l’esportazione verrà rifiutata `REPLAY_TARGET_EXISTS` senza sovrascriverla; in caso di errore nell’esportazione, `.seal` rimarrà sul disco in modo che tu possa riprovare).

## Compila dal codice sorgente

Hai bisogno di [Rust](https://rustup.rs/). La toolchain fissata (1.100.0) si installa automaticamente da `rust-toolchain.toml` alla prima compilazione.

```bash
git clone https://github.com/mcp-tool-shop-org/merchant-league.git
cd merchant-league
cargo test --workspace --locked
```

I build e i test CI vengono eseguiti su Linux e l'ambiente di lavoro viene sviluppato su Windows. Altre piattaforme non sono state testate.

Docker è necessario per creare ed eseguire l'immagine del container locale di Club Mode o per eseguire il framework autonomo `xrpld` e le suite di integrazione di Steward (i test Docker in tempo reale vengono omessi a meno che non vengano richiesti):

```bash
LEAGUE_XRPLD_LIVE=smoke cargo test -p league-standalone --test standalone_live --locked
LEAGUE_XRPLD_LIVE=full cargo test -p league-standalone -p league-steward --locked -- --test-threads=1
```

Per verificare la disponibilità della rete di test pubblica XRPL (`network_id = 1`) e dei `drand quicknet` relay prima di ospitare una tabella di Game Mode dietro Caddy 2 Auto-TLS (la guida completa è disponibile in [`docs/vps-deployment.md`](docs/vps-deployment.md)):

```bash
cargo run -p league-steward --bin league-steward --locked -- preflight
```

`bash scripts/verify.sh` esegue i controlli eseguiti da CI, ad eccezione del framework Docker autonomo e del controllo della mappa Atlas. La copertura, `cargo audit`, la creazione del sito e il test di avvio del container di Club Mode vengono eseguiti solo quando `cargo-llvm-cov`, `cargo-audit`, `npm` e Linux `docker` (con POSIX `python3` `pty`/`fcntl`/`termios`) sono disponibili, e lo script indica qualsiasi controllo che è stato omesso.

## Esegui Club Mode in Docker (build locale)

L'immagine del container di Club Mode (`league-tui`) **non è ancora stata pubblicata** in nessun registro di container; il processo multi-stadio `Dockerfile` viene creato localmente e verificato dal test di avvio offline di CI (`scripts/smoke-container.sh`, senza caricamento nel registro).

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

- **Cosa interessa.** In Club Mode offline (`league-tui`), `--save-dir` scrive dati pubblici `club-<id>.save.json`, dati privati della sessione `club-<id>.seal` (eliminati dopo l'esportazione riuscita della sessione), dati verificati `club-<id>.replay.json` e metadati diagnostici opzionali `--log-file` (senza mai registrare PIN, note di Vault, mandati, ordini in sospeso o chiavi di commit e senza eliminare le credenziali API/XRPL e le chiavi JSON sigillate in tutti e quattro i livelli di log) sulla propria macchina, senza effettuare alcuna chiamata di rete. In Game mode (`league-tui --join` / `league-relay --join`), le chiavi di sessione di un giocatore rimangono sulla propria macchina nella cartella `.league/` ignorata da Git, sotto `--save-dir` (su Windows, posiziona `--save-dir` all'interno di una cartella di proprietà dell'utente perché `.league/` eredita le autorizzazioni NTFS della cartella padre), ogni richiesta privata della sessione `GET` e `POST` viene protetta con Ed25519-signed con una distorsione del timestamp di `±60s` e controlli di replay-nonce, `--join` blocca i PIN DNS e blocca gli indirizzi privati/link-local SSRF non in loopback e l'esportazione della trascrizione rimane disattivata a meno che non venga esplicitamente richiesta. Su un host VPS di Game mode, `league-steward` associa il loopback (`127.0.0.1` / `::1`) solo dietro Caddy 2 Auto-TLS, memorizza lo stato persistente SQLite WAL + Archivist in `--data-dir` (senza seed), rifiuta `--keyring-file` o `--treasury-file` all'interno di `--data-dir` o in qualsiasi repository Git (scrivendo i file seed `0600` esclusivamente sotto `/etc/merchant-league/`) e isola le esecuzioni orarie `sqlite3 .backup` tramite `InaccessiblePaths=/etc/merchant-league`. Il relay del test su carta legge la sua chiave OpenRouter solo dalla variabile d'ambiente `OPENROUTER_API_KEY` e non effettua alcuna chiamata OpenRouter senza `--live` e un limite di credito. Le sue sessioni locali rifiutano qualsiasi chiave API, raggiungono solo un indirizzo loopback o un indirizzo VM che consenti con `--allow-vm-host` e richiedono un limite di secondi GPU. Mantiene le sue trascrizioni nella cartella del gioco che gli fornisci.
- **Cosa non interessa.** Nessun denaro reale, nessuna Mainnet e nulla al di fuori delle cartelle di cui sopra. Non c'è **telemetria**: nulla viene inviato da nessuna parte tranne le chiamate di cui una modalità ha bisogno (la Testnet, un beacon di casualità pubblico e, per il relay, OpenRouter o i server del modello locali che consenti).
- **Autorizzazioni.** Accesso alla rete pubblica XRPL e ai relay `drand quicknet` in Game mode (con Caddy 2 che termina `:80`/`:443` pubblici su un VPS mentre `league-steward` rimane solo loopback). Docker con `--network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves"` (o volume denominato `-v merchant-league-saves:/saves`) quando si esegue il container locale di Club Mode (interagendo solo con `/saves`) o Docker con la sua porta associata a `127.0.0.1` solo per il framework autonomo.
- **Protezioni.** Ogni connessione alla Testnet deve segnalare l'ID di rete della Testnet. Un trigger CI fallisce su qualsiasi nome host di Mainnet scritto nel repository al di fuori del codice fornito e un secondo trigger fallisce su qualsiasi testo che inquadra il gioco come fonte di reddito. La revisione copre ciò che un elenco di parole non può vedere.

Consulta [`SECURITY.md`](SECURITY.md) per il modello di minaccia e per sapere come segnalare una vulnerabilità.

## Documentazione

- [Manuale](https://mcp-tool-shop-org.github.io/merchant-league/handbook/)
- [Design v2](docs/design-v2.md): le regole, l'economia e le due modalità
- [Protocollo di Game mode](docs/game-mode-protocol.md): Steward `BatchV1_1` + `Clawback` clearing, `MemoData` firewall, Ed25519 messaggi sussurrati e sessioni remote `--join`
- [Distribuzione VPS](docs/vps-deployment.md): hosting di `league-steward` dietro Caddy 2 Auto-TLS, `systemd` protetto e backup WAL online SQLite
- [Design di Club mode](docs/club-mode-design.md): architettura TUI offline, Privacy Curtain e contratto di salvataggio/ripresa
- [Framework di valutazione](docs/eval-harness.md) e [Sistema di valutazione delle decisioni](docs/decision-scorer.md): benchmark AI a scaffolding fisso, `seed-block`, valutazione alla cieca e `report`
- [Framework autonomo `xrpld`](docs/standalone-xrpld.md)
- [Test su carta](docs/paper-test.md): i primi playtest, giocati su carta con sessioni AI
- [Ricevute](docs/receipts/): controlli live sulla Testnet. La Testnet viene periodicamente cancellata (ad esempio, il reset del 2026-11-25), quindi gli hash delle transazioni più vecchi smettono di essere risolti in seguito; ciò che hanno registrato e i vettori di test rimangono le prove.

## Supporto

Questo è un prototipo in fase di progettazione attiva. Segnalazioni di problemi e idee sono benvenute sul [tracker dei problemi](https://github.com/mcp-tool-shop-org/merchant-league/issues). Le versioni con tag sono prototipi di solo codice sorgente, senza garanzie di supporto. Consulta il [REGISTRO DELLE MODIFICHE](CHANGELOG.md) per i progressi.

## Licenza

[MIT](LICENSE).

---

<p align="center">Built by <a href="https://mcp-tool-shop.github.io/">MCP Tool Shop</a></p>
