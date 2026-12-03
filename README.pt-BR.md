<p align="center">
  <a href="README.ja.md">日本語</a> | <a href="README.zh.md">中文</a> | <a href="README.es.md">Español</a> | <a href="README.fr.md">Français</a> | <a href="README.hi.md">हिन्दी</a> | <a href="README.it.md">Italiano</a> | <a href="README.md">English</a>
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

Um jogo de comércio e política em turnos lentos, para quatro a seis jogadores, jogado na **Testnet** do XRP Ledger. Os jogadores podem ser pessoas ou jogadores de IA, na mesma mesa e sob as mesmas regras.

**Estado: protótipo, em fase ativa de desenvolvimento.** O **Modo Offline Club** em `league-tui` pode ser jogado a partir do código-fonte em um terminal compartilhado (`4–6` jogadores e `ClubBot` assentos, desde o lobby até o placar final da temporada e a exportação de replays, com `NO_COLOR` glifos e `--screen-reader`). O **Modo de Avaliação Automatizado** (`league-eval`, `league-scorer`, `league-relay`) executa `talk` e `--communication silent` “braços”, scripts de linha de base, manifestos de quadrado latino de 4 assentos `seed-block` (com bifurcações duplicadas do turno 0 `--init-turn0`), pontuação de decisão verificada em pontos de controle cegos e inferência agrupada por sementes em `report` (o CI usa apenas transportes simulados, sem chamadas de modelo). As **Fases do Modo de Jogo 0–4** são construídas e qualificadas ao vivo na XRPL Testnet pública (`network_id = 1`, `rippled 3.5.0-rc6`): `league-steward` binário daemon (`serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`, `GET /v1/healthz`), failover da Testnet com vários pontos de extremidade, `BatchV1_1` + `Clawback` de limpeza, `MemoData` firewall, ancoragem de consenso ao vivo com vários relés BLS12-381 `drand quicknet`, servidor reforçado com `hyper 1.12` e Ed25519 de autenticação de leitura e `--join` remoto seguro contra SSRF, WAL de único escritor SQLite + relógios de turno ancorados no livro-razão + reconciliação de falhas em 5 etapas, espelho do Arquivista + recuperação de limpeza de 3 ondas do Phoenix, guia da Mesa Diplomática, gaveta verificada no livro-razão, exportação opcional de transcrições filtradas e o `deploy/vps/` VPS Linux + Caddy 2 Auto-TLS + `systemd` + pacote de backup WAL online. A próxima etapa é a implantação do Playtest 1 do VPS ao vivo. As versões marcadas são protótipos apenas com código-fonte (`publish = false`), sem binários publicados e sem imagem de contêiner publicada. Apenas na Testnet: sem dinheiro real e sem caminho para a Mainnet.

## O jogo

- **Um círculo de comerciantes.** Cada jogador produz seus próprios bens brutos e precisa de bens dos outros jogadores para pagar suas despesas, manter suas oficinas e entregar em projetos compartilhados. Ninguém pode prosperar sozinho, e nenhum pequeno grupo também.
- **Turnos simultâneos.** Cada turno tem três fases. Os jogadores conversam e negociam no mercado aberto; em seguida, cada jogador define seus pedidos em segredo; em seguida, os pedidos de cada jogador são resolvidos de uma vez, pelas mesmas regras para todos.
- **Política.** Os conselhos definem tarifas, os cartéis podem abrir mercados privados e as concessões (charters) são rotacionadas entre os jogadores ao longo da temporada.
- **Uma temporada de 24 a 32 turnos.** Os eventos inesperados (congelamento de fornecimento, isenção de tarifas, aumento da demanda ou pico de deterioração) são previstos publicamente um turno antes de ocorrerem, e o último turno é aleatório, para que ninguém possa planejar um movimento final perfeito.
- **Pontuação.** Um jogador recebe pontos com base em seu patrimônio líquido no final, mais um cartão de objetivo oculto distribuído no início. Cada jogador tem um motivo para jogar até o último turno.
- **Mesas verificadas.** Cada mesa é gerada a partir de uma semente e verificada antes de ser distribuída. O valor inicial de cada jogador deve estar dentro de 3% da média da mesa e dentro de 7% da média quando um jogador é avaliado com base no que ele contribui para cada grupo de jogadores.

O design completo está em [`docs/design-v2.md`](docs/design-v2.md).

## Duas maneiras de jogar

| Modo | Onde ele é executado | Para quem é |
| --- | --- | --- |
| **Game mode** | a XRPL Testnet pública, com cerca de dois turnos por dia | pessoas, sozinhas ou com assentos de IA |
| **Modo de treinamento e avaliação** | um nó `xrpld` autônomo privado em um contêiner Docker local, fechando ledgers em milissegundos | Assentos de IA: treinamento, benchmarks e replays |

Ambos os modos compartilham um único mecanismo de regras. Um jogo é reproduzido exatamente a partir de sua semente e de seu registro.

## O que já está construído

| Crate | O que ele faz |
| --- | --- |
| `league-core` | O mecanismo de regras: fases de turno, contratos, pontuação, fechamento da temporada, reprodução exata, verificação offline BLS12-381 `drand quicknet`, predicados de estado e hosts de sessão isolados `ClubHost` / `EvalHost` |
| `league-error` | Representação estruturada de erros compartilhada `#![no_std]` e filtro de texto de credenciais/segredos |
| `league-seat-types` | `#![no_std]` observações seguras para o assento, DTOs de visualização, intenções de turno e modelos de visualização da tela do terminal |
| `league-seat-ui` | `#![no_std]` Modo Club e lobby remoto do Modo de Jogo, compositor, Mesa Diplomática, gaveta do livro-razão, acessibilidade (`NO_COLOR`, `--screen-reader`), revelação e renderizadores de fim de temporada |
| `league-gen` | O gerador de tabelas, com suas verificações de justiça, glossário de commodities e pools de sementes |
| `league-ledger` | O cliente XRPL Testnet com failover RPC de vários pontos de extremidade e verificação de 8 emendas. Ele recusa qualquer rede que não seja a Testnet (`network_id = 1`) |
| `league-standalone` | O conjunto `xrpld` autônomo para o modo de treinamento e qualificação do Modo de Jogo, em um contêiner fixo com recursos limitados |
| `league-steward` | Daemon do Gerenciador do Modo de Jogo de produção (`league-steward` binário: `serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`), `BatchV1_1` + `Clawback` de limpeza, `DelegateSet` Regente Permanente, `MemoData` firewall, ancoragem de consenso ao vivo com `drand quicknet`, servidor reforçado `hyper 1.12` + Ed25519 com autenticação de leitura (`/v1/healthz`), WAL de único escritor SQLite + reconciliador de falhas em 5 etapas, espelho do Arquivista, reidratador de limpeza de 3 ondas do Phoenix e limpeza de reserva de 3 ondas |
| `league-season` | As datas de reinicialização anunciadas da Testnet e a detecção de limpeza que acionam a recuperação do Phoenix |
| `league-relay` | O relé HTTP automatizado para assentos de IA (`local` compatível com OpenAI e `openrouter`), relé de sussurros Ed25519 com `IntentHeader`s tipados, assentos de IA remotos `--join` HTTPS/loopback seguros contra SSRF (com `--export-replay`), filtros rigorosos de tokens/limpeza, `eval_mode` e braços `--preview-tool <off\ | control\ | on>` |
| `league-eval` | O conjunto de ferramentas do Modo de Avaliação (`play`, `branch`, `select` em `talk` e `--communication silent` condições, mais `"ClubBot"`, `"random-legal"`, `"always-defect"` e `"tit-for-tat"` como valores de referência), o gerador de manifestos de quadrado latino com 4 assentos `seed-block` (`--init-turn0`), a aplicação forçada de restrições aos assentos, as verificações de inicialização `--serving-manifest` e o registo de informações sobre o arrependimento por decisão, mais `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join` e `report` agrupados por semente (`--seed-block`). |
| `league-scorer` | O avaliador de decisão determinístico e cego para o Modo de Avaliação (`candidates`, `score`); ele não depende de `league-eval` ou `league-relay` |
| `league-tui` | O cliente de terminal: Modo Club offline (Lobby, turnos de quatro zonas, Cortina de Privacidade com PINs opcionais, passes com tempo limitado, salvamento/retomada no meio do turno, exportação de replay) mais Modo de Jogo remoto (`--join`, Mesa Diplomática, gaveta verificada no livro-razão, `.league/` Ed25519 keystore, `SeasonMode`/`LiveClub` predefinições, exportação opcional de transcrições filtradas) |

## Jogue uma temporada

O modo Club offline executa uma temporada completa de `24..=32` rodadas em seu terminal (`4–6` assentos humanos ou `ClubBot` em uma máquina):

```bash
cargo run -p league-tui --locked -- --save-dir ./saves
```

- **Configuração do lobby:** Escolha o número de assentos (`4–6`, `Left`/`Right`), alterne cada assento entre `Human` e `ClubBot` (`Space`), digite uma semente `SeedPool::Dev` em texto claro dentro de `0..=9999` (as sementes de teste reservadas e os outros conjuntos de sementes são recusados pelo nome), escolha o tempo de cada rodada (`180–300 s`, `210 s` por padrão, ou `Untimed` com `Space`) e ative ou desative os PINs de Cortina de 4 dígitos próprios da mesa. Pressione `Enter` em **Start Club Mode Table**. Começar enquanto existir um `club-*.seal` inacabado em `--save-dir` é recusado (`UNFINISHED_SEASON_EXISTS`); depois da exportação, a mesa seguinte recebe o próximo ID de mesa livre sem sobrescrever os salvamentos anteriores. As opções de linha de comando (`--turn-clock`, `--untimed`, `--pins`) prevalecem sobre as escolhas conflitantes do lobby e do `.seal` salvo (`league-tui --help` documenta a ordem de precedência; passar os dígitos do PIN com `--pin` na linha de comando é recusado).
- **Teclas da rodada:** `1`/`2`/`3`/`Tab`/`BackTab` alternam entre as abas habilitadas do compositor (`4: Diplomatic Desk (Disabled)` continua desabilitada); `F6` move o foco entre o Livro-razão público, as abas do compositor e o Cofre privado; `[`/`]` percorrem os tipos de ação ou as seções do pacote de ordens; `Up`/`Down`/`PageUp`/`PageDown`/`Home` selecionam ou rolam; `Left`/`Right`/`+`/`-`/`Space` ajustam os campos; `e` edita substituições de texto livre; `n` edita as notas pessoais do Cofre privado; `Enter` envia uma ação, prepara uma seção do pacote ou executa o Sandbox What-If de `p`; `Del`/`Backspace`/`X` limpam as ordens preparadas; `c` alterna entre os nomes das mercadorias da guilda e os códigos de 3 letras (`[CRED]`, `[TMB]`); `d` expande ou recolhe o resumo determinístico **Previously This Season** construído a partir dos `PublicSweepReceipt`s; `r`/`F2` abre a janela da Crônica da varredura; `?`/`F1` abre a janela de referência rápida de atalhos e fases; `Ctrl+l`/`Ctrl+L` trava a sua vez e abre a Cortina de privacidade; `q`/`Esc`/`Ctrl+c` saem de forma limpa.
- **Acessibilidade e clareza ao retomar:** `league-tui` respeita `NO_COLOR` (`https://no-color.org/`, variável de ambiente não vazia) e `--no-color`, combina estados diferenciados por cor (selos de bloqueio de mercado, estados de prontidão/PIN da Cortina, trajetórias What-If de `CRED`/dívida/patrimônio, sinalizadores `PBRS`/custódia do resumo de retomada, avisos de recusa e prêmios de mandatos) com glifos `▲` / `▼` / `=`, oferece `--screen-reader` para uma visualização de turno linear em texto puro sem bordas (incluindo telas de Cortina, Espera, Lobby e Fim de temporada, preservando as etiquetas de modo `EDIT DRAFT` / `EDIT NOTES` e acompanhando a rolagem da seleção), expande automaticamente o resumo **Previously This Season** ao retomar sessões de vários turnos (`[d]` alterna) e anota `EndOfSeasonTab::Mandates` com a proveniência determinística do número do turno (`T<n>`).
- **Cortina de privacidade, tempo morto e PINs:** Cada passagem de vez, tempo esgotado e retomada no meio da temporada abre uma Cortina de privacidade pública (que limpa a tela alternativa no lugar com `CSI 2 J`, nunca com `CSI 3 J`, que apagaria o histórico de rolagem), descarta a entrada em fila e impõe um tempo morto de entrada de `400 ms` tanto ao abrir quanto ao levantar (o tempo morto ao levantar não conta no relógio do assento que chega). Pressione `Space` e depois `Enter` para levantar; se os PINs estiverem ativados, digite seu PIN mascarado de 4 dígitos (digitado apenas atrás da Cortina: a 1ª rodada o define, as passagens seguintes o verificam, tentativas erradas não geram nenhuma visão do assento e 3 erros devolvem a Cortina ao estado desarmado).
- **Relógio:** As rodadas cronometradas dividem cada orçamento em `75%` para o Subpasse A e `25%` para o Subpasse B entre todos os `H` assentos humanos (`floor(0.75 * B / H)` s e `floor(0.25 * B / H)` s). Travar antes avança imediatamente; tempos esgotados por inatividade no Subpasse B são resolvidos pela doutrina de reserva do Regente permanente.
- **Salvar e retomar:** Com `--save-dir <DIR>`, o anfitrião salva automaticamente de forma atômica em cada Cortina, no primeiro compromisso de PIN e na varredura que sai de `TalkAndMarket`. O estado público é salvo em `club-<id>.save.json`; os mandatos ocultos, os sais, as provas VRF derivadas de antemão, as notas, os pacotes não comprometidos e os PINs ficam apenas em `club-<id>.seal`. Retome quando quiser com `cargo run -p league-tui --locked -- --resume ./saves/club-1.save.json` (ou `--resume ./saves`, que seleciona a mesa do `.seal` ativo): uma retomada no meio da temporada sempre chega atrás da Cortina do assento humano ativo, com um relógio de vez novo (avançando antes os cursores `ClubBot` que estejam à frente), enquanto uma retomada depois da temporada chega direto à tela pública de revelação `Session Standby` (`AwaitingMandateReveal`) ou às abas de fim de temporada `Completed`, para que você possa tentar exportar o replay de novo. Passar `--resume` junto com um `--save-dir` diferente é recusado quando esse diretório contém outro arquivo `club-*.seal` (`UNFINISHED_SEASON_EXISTS`, com qualquer ID de mesa) ou contém `club-<id>.save.json`, `.seal` ou `.replay.json` do mesmo ID de mesa (`SEASON_SAVE_EXISTS`, exceto ao retomar uma temporada terminada cujo próprio `club-<id>.replay.json` normal, idêntico byte a byte, já está nesse diretório sem um `.save.json` ou `.seal` em conflito, para que uma nova tentativa de exportação após uma falha ao apagar o `.seal` de origem prossiga); um diretório que contém apenas uma temporada terminada e exportada com outro ID de mesa é aceito sem sobrescrever nada. Indicar um `--save-dir` inexistente ou vazio o cria, se necessário, ao exportar, e o `.seal` retomado ainda é apagado se a exportação der certo. Uma retomada no meio da temporada em outro `--save-dir` continua a temporada lá e deixa no lugar o `club-<id>.save.json` e o `.seal` do diretório original. Exportar o replay nessa mesma sessão também apaga o `.seal` original; se, em vez disso, você sair e retomar mais tarde a partir do diretório novo, o `.seal` original permanece, ainda com os valores privados dessa temporada, e faz o lobby do diretório original continuar recusando uma temporada nova (`UNFINISHED_SEASON_EXISTS`). Apague essa cópia que sobrou só depois de sair e de a temporada estar salva no diretório novo. Fora essa cópia que sobrou, mantenha o `club-<id>.save.json`, o `.seal` e o `.replay.json` de cada temporada com os nomes e no diretório que o `league-tui` lhes deu; para mover uma temporada para outro lugar, retome-a com `--save-dir <EMPTY_DIR>` em vez de renomear ou mover os arquivos à mão.
- **Fim da temporada e exportação do replay:** Depois que o Sino de encerramento fecha `TalkAndMarket`, avance pela etapa pública de espera com revelação dos mandatos (`Enter`/`Space` por assento, sem mostrar nenhum mandato antes) até a tela de fim de temporada com quatro abas (`1: Scoreboard`, `2: Mandates`, `3: Metrics & Marks`, `4: Replay Export`). Na aba 4, pressione `e` ou `Enter` para gravar e verificar `club-<id>.replay.json` e apagar o arquivo privado `.seal` (se o replay de outra temporada já ocupa esse caminho de destino, a exportação é recusada com `REPLAY_TARGET_EXISTS` sem sobrescrevê-lo; se a exportação falhar, o `.seal` fica no disco para que você possa tentar de novo).

## Construa a partir do código-fonte

Você precisa de [Rust](https://rustup.rs/). O conjunto de ferramentas fixo (1.100.0) se instala a partir de `rust-toolchain.toml` na primeira construção.

```bash
git clone https://github.com/mcp-tool-shop-org/merchant-league.git
cd merchant-league
cargo test --workspace --locked
```

O CI é construído e testado no Linux, e o espaço de trabalho é desenvolvido no Windows. Outras plataformas não foram testadas.

O Docker é necessário para construir e executar a imagem de contêiner do Modo Club local ou executar o conjunto autônomo `xrpld` e os conjuntos de integração do Gerenciador (os testes Docker ao vivo são ignorados, a menos que você os solicite):

```bash
LEAGUE_XRPLD_LIVE=smoke cargo test -p league-standalone --test standalone_live --locked
LEAGUE_XRPLD_LIVE=full cargo test -p league-standalone -p league-steward --locked -- --test-threads=1
```

Para verificar a prontidão da XRPL Testnet pública (`network_id = 1`) e `drand quicknet` relés antes de hospedar uma tabela do Modo de Jogo atrás do Caddy 2 Auto-TLS (o guia completo em [`docs/vps-deployment.md`](docs/vps-deployment.md)):

```bash
cargo run -p league-steward --bin league-steward --locked -- preflight
```

`bash scripts/verify.sh` executa as verificações que o CI executa, exceto o conjunto Docker autônomo e a verificação do mapa do Atlas. A cobertura, `cargo audit`, a construção do site e o teste de fumaça do contêiner do Modo Club retido são executados apenas quando `cargo-llvm-cov`, `cargo-audit`, `npm` e Linux `docker` (com POSIX `python3` `pty`/`fcntl`/`termios`) estiverem disponíveis, e o script lista qualquer verificação que ele tenha ignorado.

## Execute o Modo Club no Docker (construção local)

A imagem de contêiner do Modo Club (`league-tui`) **ainda não foi publicada** em nenhum registro de contêiner; o `Dockerfile` de várias etapas é construído localmente e verificado pelo teste de fumaça offline do CI (`scripts/smoke-container.sh`, sem envio para o registro).

```bash
docker build -t merchant-league:local .
mkdir -p saves
docker run --rm -it --network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves" merchant-league:local
```

No Windows com o Docker Desktop, em PowerShell:

```powershell
docker build -t merchant-league:local .
mkdir saves
docker run --rm -it --network=none -v "${PWD}/saves:/saves" merchant-league:local
```

- **Salvamentos e montagens:** No Docker Engine para Linux, o usuário padrão da imagem, `65532:65532`, não consegue gravar em um diretório do host que pertence à sua conta (ou que o `root` criou porque faltava um caminho `-v`); por isso, criar antes `./saves` e passar `--user "$(id -u):$(id -g)"` mantém os salvamentos com o seu usuário não root, sem `chmod 777` nem root. Outra opção é usar um volume nomeado do Docker (`docker run --rm -it --network=none -v merchant-league-saves:/saves merchant-league:local`, sem `--user`), que herda o diretório `/saves` da imagem, pertencente a `65532:65532`. No Docker Desktop (macOS e Windows), as permissões das montagens de diretório são virtualizadas pela máquina virtual, então o comando do PowerShell acima, e a mesma montagem no macOS, funcionam sem `--user`, enquanto shells Linux do WSL 2 podem executar o comando `--user` para Linux acima. Com o Docker Engine sem root (rootless), os IDs de usuário do contêiner são mapeados de outro jeito (dentro do contêiner seus próprios arquivos aparecem como de `root`, e qualquer outro ID é mapeado para um ID subordinado), então o comando `--user` acima não dá ao contêiner a sua própria conta; use o volume nomeado nesse caso. O Docker Desktop para Linux executa o mecanismo em uma máquina virtual e compartilha pastas com ela por um mecanismo próprio; se a montagem não conseguir salvar ali, use também o volume nomeado. Não testamos o Docker Engine sem root, o Docker Desktop para Linux nem o macOS.
- **Terminal interativo necessário:** Passe `-it` para jogar de forma interativa. Iniciar sem um TTY anexado termina com o código de saída `1`, o código `TTY_REQUIRED` e sua dica `docker run --rm -it <image>`; `--help` e `--version` terminam com o código de saída `0` sem um TTY.
- **O que a imagem contém:** Construída a partir de `rust:1.100.0-bookworm` fixada por digest (`@sha256:`) sobre `gcr.io/distroless/cc-debian12:nonroot` fixada por digest (`@sha256:`), executando por padrão como o usuário não root `65532:65532` em `WORKDIR /saves`. Sobre essa base distroless fixada (que não tem shell nem gerenciador de pacotes), o build adiciona apenas `/usr/local/bin/league-tui`, `/usr/share/doc/merchant-league/LICENSE` e um diretório `/saves` vazio pertencente a `65532:65532`: nenhuma cadeia de ferramentas, nenhum arquivo-fonte e nenhuma chamada de rede (`--network=none`).

## Segurança e dados

- **O que ele acessa.** No modo Club offline (`league-tui`), `--save-dir` grava metadados públicos `club-<id>.save.json`, privados para cada jogador `club-<id>.seal` (excluídos após a exportação bem-sucedida da reprodução), verificados `club-<id>.replay.json` e opcionais `--log-file` (nunca registrando PINs, notas do cofre, mandatos, pedidos em andamento ou sal de commit, e removendo credenciais da API/XRPL e chaves JSON seladas em todos os quatro níveis de registro) na sua própria máquina, sem nenhuma chamada de rede. No modo Jogo (`league-tui --join` / `league-relay --join`), as chaves de sessão de um jogador permanecem em sua própria máquina na pasta `.league/` ignorada pelo Git, dentro de `--save-dir` (no Windows, coloque `--save-dir` dentro de uma pasta pertencente ao usuário, porque `.league/` herda as permissões NTFS da pasta pai), cada solicitação privada `GET` e `POST` é Ed25519-signed com um desvio de carimbo de data/hora `±60s` e verificações de nonce de reprodução, `--join` fixa DNS e bloqueia endereços privados/locais não-loopback SSRF e a exportação de transcrições permanece desativada, a menos que seja explicitamente solicitada. Em um host VPS no modo Jogo, `league-steward` vincula o loopback (`127.0.0.1` / `::1`) apenas atrás do Caddy 2 Auto-TLS, armazena o estado durável SQLite WAL + Archivist em `--data-dir` (sem sementes), recusa `--keyring-file` ou `--treasury-file` dentro de `--data-dir` ou qualquer repositório Git (gravando arquivos de semente `0600` estritamente em `/etc/merchant-league/`) e isola execuções horárias `sqlite3 .backup` por meio de `InaccessiblePaths=/etc/merchant-league`. O relé de teste em papel lê sua chave OpenRouter apenas da variável de ambiente `OPENROUTER_API_KEY` e não faz nenhuma chamada OpenRouter sem `--live` e um limite de crédito. Seus assentos locais recusam qualquer chave de API, acessam apenas um endereço de loopback ou um endereço de VM que você permite com `--allow-vm-host` e precisam de um limite de segundos de GPU. Ele mantém suas transcrições na pasta do jogo que você fornece.
- **O que ele não acessa.** Nenhum dinheiro real, nenhuma Mainnet e nada fora das pastas acima. Não há **telemetria**: nada é enviado para lugar nenhum, exceto as chamadas que um modo precisa (a Testnet, um beacon de aleatoriedade público e, para o relé, OpenRouter ou os servidores de modelo locais que você permite).
- **Permissões.** Acesso à rede para a XRPL Testnet pública e relés `drand quicknet` no modo Jogo (com o Caddy 2 terminando `:80`/`:443` públicos em um VPS, enquanto `league-steward` permanece apenas em loopback). Docker com `--network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves"` (ou volume nomeado `-v merchant-league-saves:/saves`) ao executar o contêiner do modo Club local (acessando apenas `/saves`) ou Docker com sua porta vinculada a `127.0.0.1` apenas para o conjunto de ferramentas independente.
- **Proteções.** Cada conexão com a Testnet deve relatar o ID de rede da Testnet. Um gatilho de CI falha em qualquer nome de host da Mainnet gravado no repositório fora do código fornecido, e um segundo falha em cópias que enquadram o jogo como uma fonte de renda. A revisão cobre o que uma lista de palavras não pode ver.

Consulte [`SECURITY.md`](SECURITY.md) para o modelo de ameaças e como relatar uma vulnerabilidade.

## Documentação

- [Manual](https://mcp-tool-shop-org.github.io/merchant-league/handbook/)
- [Design v2](docs/design-v2.md): as regras, a economia e os dois modos
- [Protocolo do modo Jogo](docs/game-mode-protocol.md): Steward `BatchV1_1` + `Clawback`, limpeza, `MemoData` firewall, Ed25519 sussurros e sessões remotas `--join`
- [Implantação VPS](docs/vps-deployment.md): hospedagem de `league-steward` atrás do Caddy 2 Auto-TLS, `systemd` reforçado e backups online SQLite WAL
- [Design do modo Club](docs/club-mode-design.md): arquitetura TUI offline para cada jogador, Privacidade, e contrato de salvar/retomar
- [Conjunto de ferramentas de avaliação](docs/eval-harness.md) e [Pontuador de decisão](docs/decision-scorer.md): benchmarks de IA com estrutura fixa, `seed-block`, pontuação cega e `report`
- [Conjunto de ferramentas independente `xrpld`](docs/standalone-xrpld.md)
- [Teste em papel](docs/paper-test.md): os primeiros testes, jogados em papel com assentos de IA
- [Recibos](docs/receipts/): verificações da Testnet ao vivo. A Testnet é limpa periodicamente (por exemplo, o reset de 25 de novembro de 2026), portanto, hashes de transação mais antigos param de ser resolvidos depois; o que eles registraram e os vetores de teste permanecem como evidência.

## Suporte

Este é um protótipo em fase de design ativo. Problemas e ideias são bem-vindos no [rastreador de problemas](https://github.com/mcp-tool-shop-org/merchant-league/issues). As versões com tag são protótipos somente de código-fonte, sem garantia de suporte. Consulte o [CHANGELOG](CHANGELOG.md) para obter informações sobre o progresso.

## Licença

[MIT](LICENSE).

---

<p align="center">Built by <a href="https://mcp-tool-shop.github.io/">MCP Tool Shop</a></p>
