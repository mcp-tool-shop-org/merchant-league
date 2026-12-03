<p align="center">
  <a href="README.ja.md">日本語</a> | <a href="README.zh.md">中文</a> | <a href="README.md">English</a> | <a href="README.fr.md">Français</a> | <a href="README.hi.md">हिन्दी</a> | <a href="README.it.md">Italiano</a> | <a href="README.pt-BR.md">Português (BR)</a>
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

Un juego de comercio y política con turnos lentos para cuatro a seis asientos, que se juega en la **Testnet** de XRP Ledger. Los asientos pueden ser personas o jugadores de IA, en la misma mesa y bajo las mismas reglas.

**Estado: prototipo, en fase activa de diseño.** El **modo Club** sin conexión en `league-tui` se puede jugar a partir del código fuente en una terminal compartida (`4–6` jugadores humanos y `ClubBot` asientos desde el vestíbulo hasta la tabla de posiciones de final de temporada y la exportación de repeticiones, con `NO_COLOR` glifos y `--screen-reader`). El **modo de evaluación** automatizado (`league-eval`, `league-scorer`, `league-relay`) ejecuta `talk` y `--communication silent` simulaciones, pruebas de referencia basadas en scripts, manifiestos de cuadrado latino de 4 asientos `seed-block` (con bifurcaciones duplicadas de turno 0 `--init-turn0`), puntuación de decisiones verificada mediante puntos de control y agrupada por semillas `report` (el CI solo utiliza transportes simulados, sin llamadas al modelo). Las **fases 0-4 del modo de juego** se construyen y se prueban en vivo en la red de pruebas pública XRPL (`network_id = 1`, `rippled 3.5.0-rc6`): `league-steward` binario del demonio (`serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`, `GET /v1/healthz`), conmutación por error de la red de pruebas con múltiples puntos finales, `BatchV1_1` + `Clawback` limpieza, `MemoData` firewall, anclaje de consenso en vivo con múltiples retransmisores BLS12-381 `drand quicknet`, servidor reforzado `hyper 1.12` con Ed25519 autenticación de lectura y acceso remoto seguro contra SSRF `--join`, registro de escritura única SQLite WAL + relojes de turno anclados al libro mayor + reconciliación de fallos en 5 pasos, espejo del archivista + recuperación de borrado de 3 ondas Phoenix, pestaña de la mesa diplomática, cajón verificado en el libro mayor, exportación opcional de transcripciones depuradas y el `deploy/vps/` VPS Linux + Caddy 2 Auto-TLS + `systemd` + paquete de copia de seguridad WAL en línea. La siguiente fase es la implementación del primer despliegue de pruebas en vivo en el VPS. Las versiones etiquetadas son prototipos basados únicamente en el código fuente (`publish = false`), sin binarios publicados ni imágenes de contenedor publicadas. Solo para la red de pruebas: no se utiliza dinero real y no hay una ruta hacia la red principal.

## El juego

- **Un círculo de comerciantes.** Cada jugador produce sus propios bienes y necesita bienes de los demás jugadores para cubrir sus gastos, mantener sus talleres y entregar productos a proyectos compartidos. Nadie puede prosperar solo, ni tampoco un pequeño grupo.
- **Turnos simultáneos.** Cada turno tiene tres fases. Los jugadores hablan y negocian en el mercado abierto; luego, cada jugador realiza sus pedidos en secreto; luego, los pedidos de cada jugador se resuelven a la vez, según las mismas reglas para todos.
- **Política.** Los consejos establecen los aranceles, los cárteles pueden abrir mercados privados y las concesiones (charters) rotan entre los asientos a lo largo de la temporada.
- **Una temporada de 24 a 32 turnos.** Los eventos inesperados (congelación de suministros, exención de aranceles, aumento de la demanda o aumento de las pérdidas) se anuncian públicamente un turno antes de que ocurran, y el turno final se decide al azar, para que nadie pueda planificar un movimiento final perfecto.
- **Puntuación.** Un jugador obtiene su valor neto al final, más una carta de objetivo oculta que se reparte al principio. Cada jugador tiene una razón para seguir jugando hasta el último turno.
- **Mesas verificadas.** Cada mesa se genera a partir de una semilla y se verifica antes de que se reparta. El valor inicial de cada jugador debe estar dentro del 3% del promedio de la mesa, y dentro del 7% del promedio cuando se valora un jugador por lo que aporta a cada grupo de jugadores.

El diseño completo está en [`docs/design-v2.md`](docs/design-v2.md).

## Dos formas de jugar

| Modo | Dónde se ejecuta | Para quién es |
| --- | --- | --- |
| **Game mode** | la red de pruebas pública XRPL, con aproximadamente dos turnos al día | personas, solas o con asientos de IA |
| **Modo de entrenamiento y evaluación** | un nodo `xrpld` independiente privado en un contenedor Docker local, que cierra los ledgers en milisegundos | Asientos de IA: entrenamiento, pruebas de referencia y repeticiones |

Ambos modos comparten un único motor de reglas. Un juego se reproduce exactamente a partir de su semilla y su registro.

## Qué se construye

| Crate | Qué hace |
| --- | --- |
| `league-core` | El motor de reglas: fases de turno, contratos, puntuación, cierre de temporada, reproducción exacta, verificación sin conexión BLS12-381 `drand quicknet`, predicados de estado y sesiones `ClubHost` / `EvalHost` aisladas |
| `league-error` | Representación estructurada de errores compartida `#![no_std]` y depurador de texto de credenciales/secretos |
| `league-seat-types` | `#![no_std]` observaciones seguras para el asiento, DTO de vista previa, intenciones de turno y modelos de vista de pantalla de terminal |
| `league-seat-ui` | `#![no_std]` Modo Club y vestíbulo del modo de juego remoto, compositor, mesa diplomática, cajón del libro mayor, accesibilidad (`NO_COLOR`, `--screen-reader`), revelación y renderizadores de final de temporada |
| `league-gen` | El generador de tablas, con sus comprobaciones de equidad, glosario de elementos y grupos de semillas |
| `league-ledger` | El cliente de la red de pruebas XRPL con conmutación por error RPC con múltiples puntos finales y verificación de 8 enmiendas. Rechaza cualquier red que no sea la red de pruebas (`network_id = 1`) |
| `league-standalone` | El conjunto `xrpld` independiente para el modo de entrenamiento y la calificación del modo de juego, en un contenedor anclado con recursos limitados |
| `league-steward` | Demonio de gestión del modo de juego de producción (`league-steward` binario: `serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`), `BatchV1_1` + `Clawback` limpieza, `DelegateSet` Regente Permanente, `MemoData` firewall, anclaje de consenso en vivo con múltiples retransmisores `drand quicknet`, servidor reforzado `hyper 1.12` + Ed25519 con autenticación de lectura (`/v1/healthz`), registro de escritura única SQLite WAL + reconciliador de fallos en 5 pasos, espejo del archivista, rehidratador Phoenix de 3 ondas y limpieza de reserva de 3 ondas |
| `league-season` | Las fechas de restablecimiento anunciadas de la red de pruebas y la detección de borrado que impulsa la recuperación de Phoenix |
| `league-relay` | El retransmisor HTTP automatizado de asientos de IA (`local` compatible con OpenAI y `openrouter`), Ed25519 retransmisor susurrante con `IntentHeader`s tipados, asientos de IA remotos HTTPS/loopback seguros contra SSRF `--join` (con `--export-replay`), filtros estrictos de tokens/depuradores, `eval_mode` y brazos `--preview-tool <off\ | control\ | on>` |
| `league-eval` | El conjunto de herramientas para el modo de evaluación (`play`, `branch`, `select` en `talk` y `--communication silent` condiciones, además de `"ClubBot"`, `"random-legal"`, `"always-defect"` y `"tit-for-tat"` como valores de referencia), el generador de manifiestos de cuadrado latino de 4 asientos `seed-block` (`--init-turn0`), la aplicación estricta de la configuración de los asientos, las comprobaciones de inicio `--serving-manifest` y el registro de las entradas de arrepentimiento por decisión, además de `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join` y `report` agrupado por semillas (`--seed-block`). |
| `league-scorer` | El puntuador de decisiones determinista y ciego para el modo de evaluación (`candidates`, `score`); no depende de `league-eval` o `league-relay` |
| `league-tui` | El cliente de terminal: modo Club sin conexión (vestíbulo, turnos de cuatro zonas, cortina de privacidad con PIN opcionales, pases temporizados, guardar/reanudar a mitad del turno, exportación de repeticiones) más modo de juego remoto (`--join`, mesa diplomática, cajón verificado en el libro mayor, `.league/` Ed25519 almacén de claves, `SeasonMode`/`LiveClub` preajustes, exportación opcional de transcripciones depuradas) |

## Jugar una temporada

El modo **Club** sin conexión ejecuta una temporada completa de `24..=32` turnos, en modo hot-seat, en tu terminal (`4–6` asientos humanos o `ClubBot` en una sola máquina):

```bash
cargo run -p league-tui --locked -- --save-dir ./saves
```

- **Configuración del lobby:** Elige el número de asientos (`4–6`, `Left`/`Right`), alterna cada asiento entre `Human` y `ClubBot` (`Space`), introduce una semilla `SeedPool::Dev` en claro dentro de `0..=9999` (las semillas de prueba reservadas y los demás grupos se rechazan por nombre), elige el tiempo por turno (`180–300 s`, `210 s` por defecto, o `Untimed` con `Space`) y activa o desactiva los PIN de Cortina de 4 dígitos propios de la mesa. Pulsa `Enter` en **Start Club Mode Table**. Empezar mientras exista un `club-*.seal` sin terminar en `--save-dir` se rechaza (`UNFINISHED_SEASON_EXISTS`); una vez exportada, la mesa siguiente recibe el siguiente ID de mesa libre sin sobrescribir las partidas guardadas anteriores. Las opciones de línea de comandos (`--turn-clock`, `--untimed`, `--pins`) prevalecen sobre las elecciones del lobby y del `.seal` guardado que entren en conflicto (`league-tui --help` documenta la precedencia; pasar los dígitos del PIN con `--pin` en la línea de comandos se rechaza).
- **Teclas del turno:** `1`/`2`/`3`/`Tab`/`BackTab` cambian entre las pestañas del compositor habilitadas (`4: Diplomatic Desk (Disabled)` sigue deshabilitada); `F6` mueve el foco entre el Libro público, las pestañas del compositor y la Bóveda privada; `[`/`]` recorren los tipos de acción o las secciones del paquete; `Up`/`Down`/`PageUp`/`PageDown`/`Home` seleccionan o desplazan; `Left`/`Right`/`+`/`-`/`Space` ajustan campos; `e` edita sustituciones de texto libre; `n` edita las notas personales de la Bóveda privada; `Enter` envía una acción, prepara una sección del paquete o ejecuta el Sandbox What-If de `p`; `Del`/`Backspace`/`X` borran las órdenes preparadas; `c` alterna entre los nombres de bienes del gremio y los códigos de 3 letras (`[CRED]`, `[TMB]`); `d` expande o contrae el resumen determinista **Previously This Season** construido a partir de `PublicSweepReceipt`s; `r`/`F2` abre la ventana de la Crónica del barrido; `?`/`F1` abre la ventana de referencia rápida de teclas y fases; `Ctrl+l`/`Ctrl+L` bloquea tu pase y abre la Cortina de privacidad; `q`/`Esc`/`Ctrl+c` salen limpiamente.
- **Accesibilidad y claridad al reanudar:** `league-tui` respeta `NO_COLOR` (`https://no-color.org/`, variable de entorno no vacía) y `--no-color`, acompaña los estados diferenciados por color (insignias de cierre de mercado, estados de preparación/PIN de la Cortina, trayectorias What-If de `CRED`/deuda/patrimonio, indicadores `PBRS`/custodia del resumen al reanudar, avisos de rechazo y recompensas de mandatos) con glifos `▲` / `▼` / `=`, ofrece `--screen-reader` para una vista de turno lineal en texto plano sin bordes (incluyendo las pantallas de Cortina, Espera, Lobby y Fin de temporada, preservando las etiquetas de modo `EDIT DRAFT` / `EDIT NOTES` y siguiendo el desplazamiento de la selección), expande automáticamente el resumen **Previously This Season** al reanudar sesiones de varios turnos (`[d]` alterna) y anota `EndOfSeasonTab::Mandates` con la procedencia determinista del número de turno (`T<n>`).
- **Cortina de privacidad, tiempo muerto y PIN:** Cada traspaso, tiempo agotado y reanudación a mitad de temporada abre una Cortina de privacidad pública (borra la pantalla alternativa en su sitio con `CSI 2 J` y nunca con `CSI 3 J`, que purga el historial de desplazamiento), descarta la entrada en cola y aplica un tiempo muerto de entrada de `400 ms` tanto al abrirla como al levantarla (el tiempo muerto al levantarla no cuenta en el reloj del asiento que llega). Pulsa `Space` y luego `Enter` para levantarla; si los PIN están activados, escribe tu PIN de 4 dígitos enmascarado (solo se introduce tras la Cortina: el 1.er turno lo fija, los traspasos siguientes lo verifican, los intentos fallidos no generan ninguna vista de asiento y 3 fallos devuelven la Cortina a su estado sin armar).
- **Reloj:** Los turnos con tiempo reparten cada presupuesto `75%` para el Subpase A / `25%` para el Subpase B entre los `H` asientos humanos (`floor(0.75 * B / H)` s y `floor(0.25 * B / H)` s). Bloquear antes avanza de inmediato; los tiempos agotados por inactividad en el Subpase B se resuelven con la doctrina de respaldo del Regente permanente.
- **Guardar y reanudar:** Con `--save-dir <DIR>`, el anfitrión guarda automáticamente de forma atómica en cada Cortina, en el primer compromiso de PIN y en el barrido que sale de `TalkAndMarket`. El estado público se guarda en `club-<id>.save.json`; los mandatos ocultos, las sales, las pruebas VRF derivadas de antemano, las notas, los paquetes sin comprometer y los PIN se quedan únicamente en `club-<id>.seal`. Reanuda cuando quieras con `cargo run -p league-tui --locked -- --resume ./saves/club-1.save.json` (o `--resume ./saves`, que selecciona la mesa del `.seal` activo): las reanudaciones a mitad de temporada siempre llegan tras la Cortina del asiento humano activo con un reloj de pase nuevo (avanzando primero los cursores de `ClubBot` que vayan delante), mientras que las reanudaciones después de la temporada llegan directamente a la pantalla pública de revelación `Session Standby` (`AwaitingMandateReveal`) o a las pestañas de fin de temporada `Completed`, para que puedas reintentar la exportación de la repetición. Pasar `--resume` junto con un `--save-dir` distinto se rechaza cuando ese directorio contiene otro archivo `club-*.seal` (`UNFINISHED_SEASON_EXISTS`, con cualquier ID de mesa) o contiene `club-<id>.save.json`, `.seal` o `.replay.json` del mismo ID de mesa (`SEASON_SAVE_EXISTS`, salvo al reanudar una temporada terminada cuyo propio `club-<id>.replay.json` normal, idéntico byte a byte, ya está en ese directorio sin un `.save.json` o `.seal` en conflicto, de modo que un reintento de exportación tras un borrado fallido del `.seal` de origen sigue adelante); un directorio que solo contiene una temporada terminada y exportada con otro ID de mesa se acepta sin sobrescribir nada. Indicar un `--save-dir` inexistente o vacío lo crea si hace falta al exportar y sigue borrando el `.seal` reanudado si la exportación tiene éxito. Una reanudación a mitad de temporada en otro `--save-dir` continúa la temporada allí y deja en su sitio el `club-<id>.save.json` y el `.seal` del directorio original. Exportar la repetición en esa misma sesión también borra el `.seal` original; si en cambio sales y más tarde reanudas desde el directorio nuevo, el `.seal` original se queda, todavía con los valores privados de esa temporada, y hace que el lobby del directorio original siga rechazando una temporada nueva (`UNFINISHED_SEASON_EXISTS`). Borra esa copia sobrante solo después de haber salido y de que la temporada se haya guardado en el directorio nuevo. Aparte de esa copia sobrante, mantén el `club-<id>.save.json`, el `.seal` y el `.replay.json` de cada temporada con los nombres y en el directorio que les dio `league-tui`; para mover una temporada a otro sitio, reanúdala con `--save-dir <EMPTY_DIR>` en lugar de renombrar o mover los archivos a mano.
- **Fin de temporada y exportación de la repetición:** Después de que la Campana de cierre cierre `TalkAndMarket`, avanza por la etapa pública de espera con revelación de mandatos (`Enter`/`Space` por asiento, sin mostrar ningún mandato antes) para pasar a la pantalla de fin de temporada con cuatro pestañas (`1: Scoreboard`, `2: Mandates`, `3: Metrics & Marks`, `4: Replay Export`). En la pestaña 4, pulsa `e` o `Enter` para escribir y verificar `club-<id>.replay.json` y borrar el archivo privado `.seal` (si la repetición de otra temporada ya ocupa esa ruta de destino, la exportación se rechaza con `REPLAY_TARGET_EXISTS` sin sobrescribirla; si la exportación falla, el `.seal` se queda en disco para que puedas reintentarlo).

## Construir a partir del código fuente

Necesitas [Rust](https://rustup.rs/). El conjunto de herramientas anclado (1.100.0) se instala automáticamente desde `rust-toolchain.toml` en la primera compilación.

```bash
git clone https://github.com/mcp-tool-shop-org/merchant-league.git
cd merchant-league
cargo test --workspace --locked
```

El CI se compila y se prueba en Linux, y el espacio de trabajo se desarrolla en Windows. Otras plataformas no se han probado.

Se necesita Docker para construir y ejecutar la imagen de contenedor del modo Club local o para ejecutar el conjunto independiente `xrpld` y las suites de integración del administrador (las pruebas de Docker en vivo se omiten a menos que lo solicites):

```bash
LEAGUE_XRPLD_LIVE=smoke cargo test -p league-standalone --test standalone_live --locked
LEAGUE_XRPLD_LIVE=full cargo test -p league-standalone -p league-steward --locked -- --test-threads=1
```

Para verificar la preparación de la red de pruebas pública XRPL (`network_id = 1`) y `drand quicknet` retransmisores antes de alojar una tabla del modo de juego detrás de Caddy 2 Auto-TLS (el manual completo en [`docs/vps-deployment.md`](docs/vps-deployment.md)):

```bash
cargo run -p league-steward --bin league-steward --locked -- preflight
```

`bash scripts/verify.sh` ejecuta las comprobaciones que ejecuta el CI, excepto el conjunto de pruebas independiente de Docker y la comprobación del mapa de Atlas. La cobertura, `cargo audit`, la compilación del sitio y la prueba de humo (smoke test) del contenedor retenido del modo Club se ejecutan solo cuando `cargo-llvm-cov`, `cargo-audit`, `npm` y Linux `docker` (con POSIX `python3` `pty`/`fcntl`/`termios`) están disponibles, y el script enumera cualquier comprobación que haya omitido.

## Ejecutar el modo Club en Docker (compilación local)

La imagen del contenedor del modo Club (`league-tui`) aún no se ha publicado en ningún registro de contenedores; el `Dockerfile` de varias etapas se compila localmente y se verifica mediante la prueba de humo (smoke test) sin conexión del CI (`scripts/smoke-container.sh`, sin inserción en el registro).

```bash
docker build -t merchant-league:local .
mkdir -p saves
docker run --rm -it --network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves" merchant-league:local
```

En Windows con Docker Desktop, en PowerShell:

```powershell
docker build -t merchant-league:local .
mkdir saves
docker run --rm -it --network=none -v "${PWD}/saves:/saves" merchant-league:local
```

- **Guardado y montajes:** En Docker Engine para Linux, el usuario predeterminado de la imagen, `65532:65532`, no puede escribir en un directorio del host que pertenece a su cuenta (o que `root` creó porque faltaba una ruta `-v`), así que crear antes `./saves` y pasar `--user "$(id -u):$(id -g)"` mantiene las partidas guardadas a nombre de su usuario no root, sin `chmod 777` ni root. También puede usar un volumen con nombre de Docker (`docker run --rm -it --network=none -v merchant-league-saves:/saves merchant-league:local`, sin `--user`), que hereda el directorio `/saves` de la imagen, propiedad de `65532:65532`. En Docker Desktop (macOS y Windows), los permisos de los montajes enlazados se virtualizan a través de la máquina virtual, así que el comando de PowerShell de arriba, y el mismo montaje enlazado en macOS, funcionan sin `--user`, mientras que los shells Linux de WSL 2 pueden ejecutar el comando `--user` para Linux de arriba. Con Docker Engine sin root (rootless), los ID de usuario del contenedor se asignan de otra forma (dentro del contenedor sus propios archivos aparecen como de `root`, y cualquier otro ID se asigna a un ID subordinado), así que el comando `--user` de arriba no le da al contenedor su propia cuenta; use allí el volumen con nombre. Docker Desktop para Linux ejecuta el motor en una máquina virtual y comparte carpetas con ella por su propio mecanismo; si el montaje enlazado no puede guardar allí, use también el volumen con nombre. No hemos probado Docker Engine sin root, Docker Desktop para Linux ni macOS.
- **Terminal interactivo requerido:** Pase `-it` para jugar de forma interactiva. Iniciar sin un TTY conectado termina con el estado `1`, el código `TTY_REQUIRED` y su indicación `docker run --rm -it <image>`; `--help` y `--version` terminan con el estado `0` sin un TTY.
- **Qué contiene la imagen:** Se compila desde `rust:1.100.0-bookworm` fijada por digest (`@sha256:`) sobre `gcr.io/distroless/cc-debian12:nonroot` fijada por digest (`@sha256:`), y se ejecuta por defecto como el usuario no root `65532:65532` en `WORKDIR /saves`. Sobre esa base distroless fijada (que no incluye shell ni gestor de paquetes), la compilación solo añade `/usr/local/bin/league-tui`, `/usr/share/doc/merchant-league/LICENSE` y un directorio `/saves` vacío, propiedad de `65532:65532`: sin cadena de herramientas, sin archivos fuente y sin ninguna llamada de red (`--network=none`).

## Seguridad y datos

- **Qué afecta.** En el modo Club sin conexión (`league-tui`), `--save-dir` escribe metadatos públicos `club-<id>.save.json`, privados para cada jugador `club-<id>.seal` (eliminados al exportar la repetición con éxito), verificados `club-<id>.replay.json` y opcionales `--log-file` (nunca registra PIN, notas de la bóveda, requisitos, pedidos pendientes o valores hash de confirmación, y elimina las credenciales de API/XRPL y las claves JSON selladas en los cuatro niveles de registro) en su propia máquina, sin realizar ninguna llamada de red. En el modo de juego (`league-tui --join` / `league-relay --join`), las claves de sesión de un jugador permanecen en su propia máquina, en la carpeta `.league/` que se ignora en Git, dentro de `--save-dir` (en Windows, coloque `--save-dir` dentro de una carpeta propiedad del usuario, ya que `.league/` hereda los permisos NTFS de su carpeta principal), cada solicitud privada para cada jugador `GET` y `POST` se Ed25519-signed con una diferencia de marca de tiempo de `±60s` y se realizan comprobaciones de nonce de repetición, `--join` fija DNS y bloquea las direcciones privadas/de enlace local SSRF que no son de bucle, y la exportación de transcripciones permanece desactivada a menos que se solicite explícitamente. En un host VPS en modo de juego, `league-steward` se vincula a la interfaz de bucle (`127.0.0.1` / `::1`) solo detrás de Caddy 2 Auto-TLS, almacena el estado duradero SQLite WAL + Archivist en `--data-dir` (sin semillas), rechaza `--keyring-file` o `--treasury-file` dentro de `--data-dir` o cualquier repositorio Git (escribiendo los archivos de semilla `0600` estrictamente en `/etc/merchant-league/`) y aísla las ejecuciones horarias `sqlite3 .backup` a través de `InaccessiblePaths=/etc/merchant-league`. El relé de prueba en papel lee su clave OpenRouter solo de la variable de entorno `OPENROUTER_API_KEY` y no realiza ninguna llamada OpenRouter sin `--live` y un límite de crédito. Sus asientos locales rechazan cualquier clave de API, solo alcanzan una dirección de bucle o una dirección de máquina virtual que permite con `--allow-vm-host` y necesitan un límite de segundos de GPU. Mantiene sus transcripciones en la carpeta del juego que le proporcione.
- **Qué no afecta.** No hay dinero real, no hay Mainnet y nada fuera de las carpetas anteriores. No hay **telemetría**: no se envía nada a ninguna parte, excepto las llamadas que necesita un modo (la Testnet, un faro de aleatoriedad público y, para el relé, OpenRouter o los servidores de modelo locales que permite).
- **Permisos.** Acceso de red a la red pública XRPL Testnet y a los relés `drand quicknet` en el modo de juego (con Caddy 2 que termina las conexiones públicas `:80`/`:443` en un VPS, mientras que `league-steward` permanece solo en la interfaz de bucle). Docker con `--network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves"` (o volumen con nombre `-v merchant-league-saves:/saves`) al ejecutar el contenedor del modo Club local (afectando solo a `/saves`), o Docker con su puerto vinculado a `127.0.0.1` solo para el conjunto de herramientas independiente.
- **Protecciones.** Cada conexión a Testnet debe informar el ID de red de Testnet. Un disparador de CI falla en cualquier nombre de host de Mainnet escrito en el repositorio fuera del código proporcionado y un segundo falla en el contenido que presenta el juego como una fuente de ingresos. La revisión cubre lo que una lista de palabras no puede ver.

Consulte [`SECURITY.md`](SECURITY.md) para conocer el modelo de amenazas y cómo informar sobre una vulnerabilidad.

## Documentación

- [Manual](https://mcp-tool-shop-org.github.io/merchant-league/handbook/)
- [Diseño v2](docs/design-v2.md): las reglas, la economía y los dos modos
- [Protocolo del modo de juego](docs/game-mode-protocol.md): Steward `BatchV1_1` + `Clawback` clearing, `MemoData` firewall, Ed25519 whispers y sesiones remotas `--join`
- [Implementación de VPS](docs/vps-deployment.md): alojamiento de `league-steward` detrás de Caddy 2 Auto-TLS, `systemd` reforzado y copias de seguridad de WAL en línea SQLite
- [Diseño del modo Club](docs/club-mode-design.md): arquitectura TUI sin conexión para cada jugador, Privacy Curtain y contrato de guardar/reanudar
- [Conjunto de herramientas de evaluación](docs/eval-harness.md) y [Evaluador de decisiones](docs/decision-scorer.md): puntos de referencia de IA de andamiaje fijo, `seed-block`, puntuación ciega y `report`
- [Conjunto de herramientas independiente `xrpld`](docs/standalone-xrpld.md)
- [Prueba en papel](docs/paper-test.md): las primeras pruebas, realizadas en papel con asientos de IA
- [Recibos](docs/receipts/): comprobaciones en vivo de Testnet. La Testnet se borra periódicamente (por ejemplo, el restablecimiento del 2026-11-25), por lo que los hash de transacción más antiguos dejan de resolverse después; lo que registraron y los vectores de prueba, siguen siendo la evidencia.

## Soporte

Este es un prototipo en fase de diseño activo. Los problemas y las ideas son bienvenidos en el [rastreador de problemas](https://github.com/mcp-tool-shop-org/merchant-league/issues). Las versiones etiquetadas son prototipos de solo código fuente, sin garantías de soporte. Consulte el [REGISTRO DE CAMBIOS](CHANGELOG.md) para conocer el progreso.

## Licencia

[MIT](LICENSE).

---

<p align="center">Built by <a href="https://mcp-tool-shop.github.io/">MCP Tool Shop</a></p>
