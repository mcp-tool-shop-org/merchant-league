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

**Estado: prototipo, en fase activa de diseño.** El modo **Club** sin conexión en `league-tui` se puede jugar a partir del código fuente en una terminal compartida (`4–6` jugadores y `ClubBot` asientos, desde el vestíbulo hasta la tabla de posiciones y la exportación de repeticiones al final de la temporada, con `NO_COLOR` glifos y `--screen-reader`). El **modo de evaluación** automatizado (`league-eval`, `league-scorer`, `league-relay`) ejecuta `talk` y `--communication silent` rondas, con valores de referencia definidos por programación, 4 asientos en un diseño latino `seed-block`, puntuación de decisiones verificada de forma ciega en puntos de control y `report` inferencia agrupada por semillas (CI utiliza solo transportes simulados, sin llamadas al modelo). Las **fases 0–3 del modo de juego** se construyen y se verifican de extremo a extremo frente a `xrpld 3.4.1` independiente y HTTP de bucle cerrado (`league-steward` `BatchV1_1` + `Clawback` de limpieza, `MemoData` firewall, verificación sin conexión de BLS12-381 `drand quicknet`, Ed25519 retransmisión confidencial con `IntentHeader` tipificados, espejo de Archivista + recuperación de 3 ondas de Phoenix, pestaña de la Mesa Diplomática, cajón verificado en el libro mayor y `league-tui --join`/`league-relay --join` remoto con `SeasonMode`/`LiveClub` preestablecidos y exportación opcional de transcripciones depuradas). La siguiente fase es la red del modo de juego de la red de pruebas pública y la prueba de juego 1 (fase 4). Las versiones etiquetadas son prototipos solo con código fuente (`publish = false`), sin binarios publicados ni imágenes de contenedor publicadas. Solo para la red de pruebas: no se utiliza dinero real y no hay una vía de acceso a la red principal.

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
| **Game mode** | la red de pruebas pública XRPL, con aproximadamente dos rondas al día | personas, solas o con asientos de IA |
| **Modo de entrenamiento y evaluación** | un nodo `xrpld` independiente privado en un contenedor Docker local, que cierra los ledgers en milisegundos | Asientos de IA: entrenamiento, puntos de referencia y repeticiones |

Ambos modos comparten un motor de reglas. Un juego se reproduce exactamente a partir de su semilla y su registro.

## Qué se construye

| Crate | Qué hace |
| --- | --- |
| `league-core` | El motor de reglas: fases de la ronda, contratos, puntuación, cierre de la temporada, reproducción exacta, verificación sin conexión de BLS12-381 `drand quicknet`, predicados de estado y sesiones `ClubHost`/`EvalHost` aisladas |
| `league-error` | Representación estructurada de errores compartida `#![no_std]` y herramienta para eliminar información confidencial o secretos del texto. |
| `league-seat-types` | `#![no_std]` observaciones seguras para cada asiento, DTO de vista previa, intenciones de la ronda y modelos de vista de la pantalla de la terminal |
| `league-seat-ui` | `#![no_std]` Modo Club y vestíbulo del modo de juego remoto, compositor, Mesa Diplomática, cajón del libro mayor, accesibilidad (`NO_COLOR`, `--screen-reader`), revelación y renderizadores de fin de temporada |
| `league-gen` | El generador de tablas, con sus comprobaciones de equidad, glosario de productos básicos y grupos de semillas |
| `league-ledger` | El cliente de la red de pruebas XRPL. Rechaza cualquier red que no sea la red de pruebas |
| `league-standalone` | El conjunto `xrpld` independiente para el modo de entrenamiento y la calificación del modo de juego, en un contenedor anclado con recursos limitados |
| `league-steward` | Liquidación del administrador del modo de juego (`BatchV1_1` + `Clawback` de limpieza, `DelegateSet` Standing Regent, `MemoData` firewall), espejo de Archivista, rehidratador de Phoenix de 3 ondas y coordinador de tablas de bucle cerrado `--join` |
| `league-season` | Las fechas de restablecimiento anunciadas de la red de pruebas y la detección de borrado que impulsa la recuperación de Phoenix |
| `league-relay` | La retransmisión HTTP automatizada del asiento de IA (`local` compatible con OpenAI y `openrouter`), Ed25519 retransmisión confidencial con `IntentHeader` tipificados, `--join` asientos de IA remotos, filtros estrictos de tokens/depuradores, `eval_mode` y brazos `--preview-tool <off\|control\|on>` |
| `league-eval` | El conjunto de herramientas para el modo de evaluación (`play`, `branch`, `select` en `talk` y `--communication silent` condiciones, además de `"ClubBot"`, `"random-legal"`, `"always-defect"` y `"tit-for-tat"` como valores de referencia), el generador de manifiestos de cuadrado latino de 4 asientos `seed-block`, la aplicación estricta de la configuración de los asientos, las comprobaciones de inicio `--serving-manifest` y el registro de las entradas de arrepentimiento por decisión, además de `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join` y `report` agrupado por semillas. |
| `league-scorer` | El puntificador de decisiones determinista y ciego para el modo de evaluación (`candidates`, `score`); no depende de `league-eval` o `league-relay` |
| `league-tui` | El cliente de la terminal: modo Club sin conexión (vestíbulo, rondas de cuatro zonas, cortina de privacidad con PIN opcionales, pases temporizados, guardar/reanudar a mitad de la ronda, exportación de repeticiones) más modo de juego de bucle cerrado (`--join`, Mesa Diplomática, cajón verificado en el libro mayor, `.league/` Ed25519 almacén de claves, `SeasonMode`/`LiveClub` preestablecidos, exportación opcional de transcripciones depuradas) |

## Jugar una temporada

El modo **Club** sin conexión ejecuta una temporada completa de `24..=32` turnos, en modo hot-seat, en tu terminal (`4–6` asientos humanos o `ClubBot` en una sola máquina):

```bash
cargo run -p league-tui --locked -- --save-dir ./saves
```

- **Configuración del lobby:** Elige el número de asientos (`4–6`, `Left`/`Right`), alterna cada asiento entre `Human` y `ClubBot` (`Space`), introduce una semilla `SeedPool::Dev` en claro dentro de `0..=9999` (las semillas de prueba reservadas y los demás grupos se rechazan por nombre), elige el tiempo por turno (`180–300 s`, `210 s` por defecto, o `Untimed` con `Space`) y activa o desactiva los PIN de Cortina de 4 dígitos propios de la mesa. Pulsa `Enter` en **Start Club Mode Table**. Empezar mientras exista un `club-*.seal` sin terminar en `--save-dir` se rechaza (`UNFINISHED_SEASON_EXISTS`); una vez exportada, la mesa siguiente recibe el siguiente ID de mesa libre sin sobrescribir las partidas guardadas anteriores. Las opciones de línea de comandos (`--turn-clock`, `--untimed`, `--pins`) prevalecen sobre las elecciones del lobby y del `.seal` guardado que entren en conflicto (`league-tui --help` documenta la precedencia; pasar los dígitos del PIN con `--pin` en la línea de comandos se rechaza).
- **Teclas del turno:** `1`/`2`/`3`/`Tab`/`BackTab` cambian entre las pestañas del compositor habilitadas (`4: Diplomatic Desk (Disabled)` sigue deshabilitada); `F6` mueve el foco entre el Libro público, las pestañas del compositor y la Bóveda privada; `[`/`]` recorren los tipos de acción o las secciones del paquete; `Up`/`Down`/`PageUp`/`PageDown`/`Home` seleccionan o desplazan; `Left`/`Right`/`+`/`-`/`Space` ajustan campos; `e` edita sustituciones de texto libre; `n` edita las notas personales de la Bóveda privada; `Enter` envía una acción, prepara una sección del paquete o ejecuta el Sandbox What-If de `p`; `Del`/`Backspace`/`X` borran las órdenes preparadas; `c` alterna entre los nombres de bienes del gremio y los códigos de 3 letras (`[CRED]`, `[TMB]`); `d` expande o contrae el resumen determinista **Previously This Season** construido a partir de `PublicSweepReceipt`s; `r`/`F2` abre la ventana de la Crónica del barrido; `Ctrl+l`/`Ctrl+L` bloquea tu pase y abre la Cortina de privacidad; `q`/`Esc`/`Ctrl+c` salen limpiamente.
- **Accesibilidad y claridad al reanudar:** `league-tui` respeta `NO_COLOR` (`https://no-color.org/`, variable de entorno no vacía) y `--no-color`, acompaña los estados diferenciados por color (insignias de cierre de mercado, estados de preparación/PIN de la Cortina, trayectorias What-If de `CRED`/deuda/patrimonio, indicadores `PBRS`/custodia del resumen al reanudar, avisos de rechazo y recompensas de mandatos) con glifos `▲` / `▼` / `=`, ofrece `--screen-reader` para una vista de turno lineal en texto plano sin bordes (incluyendo las pantallas de Cortina, Espera, Lobby y Fin de temporada, preservando las etiquetas de modo `EDIT DRAFT` / `EDIT NOTES` y siguiendo el desplazamiento de la selección), expande automáticamente el resumen **Previously This Season** al reanudar sesiones de varios turnos (`[d]` alterna) y anota `EndOfSeasonTab::Mandates` con la procedencia determinista del número de turno (`T<n>`).
- **Cortina de privacidad, tiempo muerto y PIN:** Cada traspaso, tiempo agotado y reanudación a mitad de temporada abre una Cortina de privacidad pública (borra la pantalla alternativa en su sitio con `CSI 2 J` y nunca con `CSI 3 J`, que purga el historial de desplazamiento), descarta la entrada en cola y aplica un tiempo muerto de entrada de `400 ms` tanto al abrirla como al levantarla (el tiempo muerto al levantarla no cuenta en el reloj del asiento que llega). Pulsa `Space` y luego `Enter` para levantarla; si los PIN están activados, escribe tu PIN de 4 dígitos enmascarado (solo se introduce tras la Cortina: el 1.er turno lo fija, los traspasos siguientes lo verifican, los intentos fallidos no generan ninguna vista de asiento y 3 fallos devuelven la Cortina a su estado sin armar).
- **Reloj:** Los turnos con tiempo reparten cada presupuesto `75%` para el Subpase A / `25%` para el Subpase B entre los `H` asientos humanos (`floor(0.75 * B / H)` s y `floor(0.25 * B / H)` s). Bloquear antes avanza de inmediato; los tiempos agotados por inactividad en el Subpase B se resuelven con la doctrina de respaldo del Regente permanente.
- **Guardar y reanudar:** Con `--save-dir <DIR>`, el anfitrión guarda automáticamente de forma atómica en cada Cortina, en el primer compromiso de PIN y en el barrido que sale de `TalkAndMarket`. El estado público se guarda en `club-<id>.save.json`; los mandatos ocultos, las sales, las pruebas VRF derivadas de antemano, las notas, los paquetes sin comprometer y los PIN se quedan únicamente en `club-<id>.seal`. Reanuda cuando quieras con `cargo run -p league-tui --locked -- --resume ./saves/club-1.save.json` (o `--resume ./saves`, que selecciona la mesa del `.seal` activo): las reanudaciones a mitad de temporada siempre llegan tras la Cortina del asiento humano activo con un reloj de pase nuevo (avanzando primero los cursores de `ClubBot` que vayan delante), mientras que las reanudaciones después de la temporada llegan directamente a la pantalla pública de revelación `Session Standby` (`AwaitingMandateReveal`) o a las pestañas de fin de temporada `Completed`, para que puedas reintentar la exportación de la repetición. Pasar `--resume` junto con un `--save-dir` distinto se rechaza cuando ese directorio contiene otro archivo `club-*.seal` (`UNFINISHED_SEASON_EXISTS`, con cualquier ID de mesa) o contiene `club-<id>.save.json`, `.seal` o `.replay.json` del mismo ID de mesa (`SEASON_SAVE_EXISTS`, salvo al reanudar una temporada terminada cuyo propio `club-<id>.replay.json` normal, idéntico byte a byte, ya está en ese directorio sin un `.save.json` o `.seal` en conflicto, de modo que un reintento de exportación tras un borrado fallido del `.seal` de origen sigue adelante); un directorio que solo contiene una temporada terminada y exportada con otro ID de mesa se acepta sin sobrescribir nada. Indicar un `--save-dir` inexistente o vacío lo crea si hace falta al exportar y sigue borrando el `.seal` reanudado si la exportación tiene éxito. Una reanudación a mitad de temporada en otro `--save-dir` continúa la temporada allí y deja en su sitio el `club-<id>.save.json` y el `.seal` del directorio original. Exportar la repetición en esa misma sesión también borra el `.seal` original; si en cambio sales y más tarde reanudas desde el directorio nuevo, el `.seal` original se queda, todavía con los valores privados de esa temporada, y hace que el lobby del directorio original siga rechazando una temporada nueva (`UNFINISHED_SEASON_EXISTS`). Borra esa copia sobrante solo después de haber salido y de que la temporada se haya guardado en el directorio nuevo. Aparte de esa copia sobrante, mantén el `club-<id>.save.json`, el `.seal` y el `.replay.json` de cada temporada con los nombres y en el directorio que les dio `league-tui`; para mover una temporada a otro sitio, reanúdala con `--save-dir <EMPTY_DIR>` en lugar de renombrar o mover los archivos a mano.
- **Fin de temporada y exportación de la repetición:** Después de que la Campana de cierre cierre `TalkAndMarket`, avanza por la etapa pública de espera con revelación de mandatos (`Enter`/`Space` por asiento, sin mostrar ningún mandato antes) para pasar a la pantalla de fin de temporada con cuatro pestañas (`1: Scoreboard`, `2: Mandates`, `3: Metrics & Marks`, `4: Replay Export`). En la pestaña 4, pulsa `e` o `Enter` para escribir y verificar `club-<id>.replay.json` y borrar el archivo privado `.seal` (si la repetición de otra temporada ya ocupa esa ruta de destino, la exportación se rechaza con `REPLAY_TARGET_EXISTS` sin sobrescribirla; si la exportación falla, el `.seal` se queda en disco para que puedas reintentarlo).

## Construir desde el código fuente

Necesita [Rust](https://rustup.rs/). La cadena de herramientas fijada (1.100.0) se instala automáticamente desde `rust-toolchain.toml` en la primera compilación.

```bash
git clone https://github.com/mcp-tool-shop-org/merchant-league.git
cd merchant-league
cargo test --workspace --locked
```

Las compilaciones e pruebas de CI se realizan en Linux, y el espacio de trabajo se desarrolla en Windows. Otras plataformas no se han probado.

Se necesita Docker para construir y ejecutar la imagen de contenedor del modo Club local o para ejecutar los conjuntos de integración independientes de `xrpld` y Steward (las pruebas de Docker en vivo se omiten a menos que las solicite):

```bash
LEAGUE_XRPLD_LIVE=smoke cargo test -p league-standalone --test standalone_live --locked
LEAGUE_XRPLD_LIVE=full cargo test -p league-standalone -p league-steward --locked -- --test-threads=1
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

- **Qué afecta.** En el modo Club sin conexión (`league-tui`), `--save-dir` escribe metadatos públicos `club-<id>.save.json`, metadatos privados de la sesión `club-<id>.seal` (eliminados al exportar la repetición), metadatos verificados `club-<id>.replay.json` y metadatos opcionales `--log-file` (nunca registra los PIN, las notas de la bóveda, los mandatos, los pedidos pendientes o las claves de confirmación, y elimina las credenciales de la API/XRPL y las claves JSON selladas en los cuatro niveles de registro) en su propia máquina, sin realizar ninguna llamada de red. En el modo de juego (`league-tui --join` / `league-relay --join`), las claves de sesión de un jugador permanecen en su propia máquina, en la carpeta `.league/` ignorada por Git, dentro de `--save-dir` (en Windows, coloque `--save-dir` dentro de una carpeta propiedad del usuario, ya que `.league/` hereda los permisos de su carpeta principal) y nunca se registran, y la exportación de la transcripción permanece desactivada a menos que se solicite explícitamente. El relé de prueba lee su clave OpenRouter solo de la variable de entorno `OPENROUTER_API_KEY` y no realiza ninguna llamada OpenRouter sin `--live` y un límite de crédito. Sus sesiones locales rechazan cualquier clave de API, solo se conectan a una dirección de bucle o a una dirección de máquina virtual que permita `--allow-vm-host` y necesitan un límite de segundos de GPU. Mantiene sus transcripciones en la carpeta del juego que le proporcione.
- **Qué no afecta.** No afecta a dinero real, ni a Mainnet, ni a nada fuera de las carpetas mencionadas. No hay **telemetría**: no se envía nada a ningún lugar, excepto las llamadas que necesita un modo (Testnet, un faro de aleatoriedad público y, para el relé, OpenRouter o los servidores de modelo locales que permita).
- **Permisos.** Acceso a la red de Testnet en el modo de juego. Docker con `--network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves"` (o volumen con nombre `-v merchant-league-saves:/saves`) al ejecutar el contenedor del modo Club local (solo afecta a `/saves`), o Docker con su puerto vinculado a `127.0.0.1` solo para el entorno independiente.
- **Medidas de seguridad.** Cada conexión a Testnet debe informar del ID de red de Testnet. Un sistema de detección de intrusos falla si se escribe cualquier nombre de host de Mainnet en el repositorio fuera del código proporcionado, y otro falla si se copia contenido que presenta el juego como una fuente de ingresos. La revisión cubre lo que una lista de palabras no puede ver.

Consulte [`SECURITY.md`](SECURITY.md) para conocer el modelo de amenazas y cómo informar sobre una vulnerabilidad.

## Documentación

- [Manual](https://mcp-tool-shop-org.github.io/merchant-league/handbook/)
- [Diseño v2](docs/design-v2.md): las reglas, la economía y los dos modos
- [Protocolo del modo de juego](docs/game-mode-protocol.md): Steward `BatchV1_1` + `Clawback`, limpieza, `MemoData` firewall, Ed25519 mensajes privados y sesiones remotas `--join`
- [Diseño del modo Club](docs/club-mode-design.md): arquitectura TUI sin conexión, Cortina de privacidad y contrato de guardar/reanudar
- [Entorno de evaluación](docs/eval-harness.md) y [Evaluador de decisiones](docs/decision-scorer.md): puntos de referencia de IA con estructura fija, `seed-block`, evaluación ciega y `report`
- [Entorno independiente `xrpld`](docs/standalone-xrpld.md)
- [Prueba en papel](docs/paper-test.md): las primeras pruebas, realizadas en papel con sesiones de IA
- [Registros](docs/receipts/): comprobaciones en vivo de Testnet. Testnet se borra periódicamente (por ejemplo, el restablecimiento del 25 de noviembre de 2026), por lo que los hash de transacciones más antiguos dejan de resolverse después; lo que registraron y los vectores de prueba permanecen como prueba.

## Soporte

Este es un prototipo en fase de diseño activo. Los problemas y las ideas son bienvenidos en el [rastreador de problemas](https://github.com/mcp-tool-shop-org/merchant-league/issues). Las versiones etiquetadas son prototipos de solo código fuente, sin garantías de soporte. Consulte el [REGISTRO DE CAMBIOS](CHANGELOG.md) para conocer el progreso.

## Licencia

[MIT](LICENSE).

---

<p align="center">Built by <a href="https://mcp-tool-shop.github.io/">MCP Tool Shop</a></p>
