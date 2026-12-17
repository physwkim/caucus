# caucus — design.md

> Rust로 구현하는 **AI 에이전트 팀용 라이브 터미널 멀티플렉서**.
>
> **2026-05-16 피벗.** caucus는 "tmux 위의 비동기 회의 프로토콜"에서 "자체
> 라이브 멀티플렉서"로 목적을 바꿨다. 본 문서는 전체가 새 모델 기준이다 —
> 구 모델(tmux pane·파일 sentinel·비동기 라운드)의 설명은 더 이상 남아 있지 않다.

## 0. 결정 사항 (locked, 2026-05-16 피벗 반영)

| # | 결정 |
|---|---|
| 1 | 이름: `caucus`. 경로: `~/codes/caucus`. |
| 2 | 실행 모델 = **caucus 자체 멀티플렉서**. 장기 실행 풀스크린 TUI 프로세스. agent는 caucus가 관리하는 **패널별 PTY**에서 도는 `claude` / `codex` CLI 프로세스. tmux / zellij 의존 없음 — 둘은 분석 레퍼런스(kodex 적재)일 뿐. |
| 3 | VT 레이어 = **공개 크레이트** (경로 B-i): `vte`(escape-sequence 파서) + `portable-pty`(PTY 관리) + `ratatui`(패널 레이아웃·렌더). caucus가 직접 짜는 것은 grid `vte::Perform` 구현(~2-4k LOC) 하나뿐이며 zellij `zellij-server/src/panes/grid.rs`를 라인 단위 레퍼런스로 쓴다. zellij 크레이트 통째 vendor는 기각 — grid가 `output`/`tab`/`ui`/`route`/`screen`/`thread_bus` + `zellij-utils` ~140k LOC와 결합되어 깨끗한 추출 불가. |
| 4 | **main worker** = caucus 패널 중 하나에서 도는 주(主) 에이전트(Claude Code). 사용자가 직접 대화한다. main은 작업을 sub-task로 분해해 — 간단한 건 자기 패널에서 직접 처리하고, 병렬화 이득이 있는 건 **caucus MCP 서버**의 21개 툴(`send_keys` / `send_key` / `broadcast` / `ctrl_c` / `read_panel` / `spawn_role` / `kill_panel` / `restart_panel` / `list_panels` / `list_hosts` / `queue_tasks` / `collect_workers` / `stop_watching` / `read_menu` / `select_option` / `wait` / `delegate` / `task_reply` / `task_cancel` / `task_get` / `task_list`)로 sub-agent 패널을 띄워 분배·관리·병합한다. 구 'CEO' 명칭은 폐기 — 수동적 보스가 아니라 직접 일하며 sub-agent를 지휘하는 메인 워커. main 백엔드 CLI는 `--agent-cli claude\|codex`로 선택한다(기본 `claude`). codex를 고르면 caucus MCP 서버를 `-c mcp_servers.caucus.command/args/tool_timeout_sec`로 등록한다 — codex에는 `--mcp-config`가 없고 `[mcp_servers.<name>]` config로만 MCP를 받기 때문(claude는 `--mcp-config`를 쓴다). 어느 백엔드든 동일한 21개 툴로 sub-agent를 지휘한다. |
| 5 | 턴 완료 신호 = Claude `Stop` hook이 **caucus 실행 프로세스의 소켓에 post**한다. 파일 sentinel(`*.sentinel.json`) + 폴링 watcher는 폐기. codex에는 Stop hook이 없으므로 codex 패널마다 `-c notify=[caucus, "signal", "codex-notify", …]`를 주입한다 — codex는 `agent-turn-complete`에 그 program을 호출하며 이벤트 JSON을 마지막 argv로 붙인다(실측 검증). `caucus signal codex-notify`가 그 JSON을 파싱해 claude Stop hook과 동일한 `TurnSignal{Stop}`을 같은 소켓에 post한다. codex 패널은 Screen 모드라 그 Stop은 턴을 바꾸지 않고, 턴은 화면이 닫는다(§7.11). |
| 6 | "라운드" 개념은 **폐지** — 파일 안건 broadcast + `response-*.md` 수집도, 여러 패널을 한 묶음으로 기다리는 배리어도 없다. main이 패널에 라이브로 키를 입력하면 caucus가 그 워커를 감시하고, §5의 턴 완료 신호로 **워커별로** 결과를 되돌린다(main이 바쁜 동안 정착한 워커들은 메시지 하나로 함께 간다). |
| 7 | Role 정의: `~/.caucus/roles.toml` (전역) + `<repo>/.caucus/roles.toml` (프로젝트 오버라이드, 우선). |
| 8 | 실행 단계 worktree per role 유지. Agent manifest 위치: `<repo>/.caucus/sessions/<session_id>/agents/<agent_id>.{md,json}`. `.gitignore`에 `.caucus/` 추가 권장. |
| 9 | agent 백엔드 CLI = **다중**: `claude` / `codex`. role의 `agent_cli` 필드로 선택. main은 `spawn_role` 시 모델과 백엔드 CLI를 **자체 판단으로** 지정한다 — caucus 코어는 메커니즘만 제공하고 어떤 모델/CLI를 쓸지는 main의 판단. |
| 10 | 패널은 **동적**. main이 `spawn_role` / `kill_panel` MCP 툴로 sub-agent 수를 늘이고 줄이며, caucus는 그때마다 레이아웃을 reflow한다. 고정 roster 가정 없음. |
| 11 | caucus 패널은 **완전한 양방향 인터랙티브 터미널**. 단순 관찰·제어가 아니라, 로그인 / OAuth 디바이스 코드 / 기타 대화형 프롬프트를 사용자가 패널에 직접 입력하거나 main이 `send_keys`로 처리할 수 있다. PTY 입력은 완전 양방향. |
| 12 | **토큰·효율 관리는 main의 자체 판단.** main은 패널별 토큰 사용량을 `read_panel`로 읽고, 필요 시 각 agent에 `/compact` · `/clear` 등 슬래시 커맨드를 `send_keys`로 보낸다. caucus 코어는 토큰 사용량을 노출만 하고 정책은 main이 결정한다. |
| 13 | **중첩 sub-agent 금지.** 어떤 agent도(main 포함) 자기 Claude Code / Codex 세션 안에서 `Task` 류 in-session sub-agent를 띄우지 않는다. 모든 sub-agent는 caucus가 관리하는 *관찰 가능한 패널*이어야 한다 — 보이지 않는 프로세스는 "모든 세션을 본다"는 caucus의 존재 이유를 깨뜨린다. 각 agent는 위임받은 작업을 자기 패널에서 직접 수행하고, main은 위임을 `Task`가 아니라 `spawn_role` + `send_keys`(패널 제어)로 한다. role의 `allowed_tools`에 `Task`를 포함하지 않는다. |
| 14 | **main은 화면을 실시간으로 경주하지 않는다.** 빠르게 스크롤되는 패널 출력은 *사람의 라이브 뷰*용이고, main은 caucus가 캡처한 영속 기록을 자기 페이스로 읽는다. caucus는 패널별 스크롤백 버퍼 + 턴 경계(`PromptDelivered`…`TurnCompleted`)로 구간된 append-only 출력 로그를 유지하며, `read_panel`은 `screen` / `scrollback` / `since_last_turn` / `last_message` / `turn`(인덱스로 과거 턴) 모드로 턴 출력 전체를 빠짐없이 돌려준다(§8.5). |
| 15 | sub-agent 모델 = **동적 병렬 워커**. main은 작업을 sub-task로 쪼개 동질적인 sub-agent를 병렬로 spawn하고 각자에 sub-task를 배분·관리·병합한다. 고정된 "전문가 팀"이 아니라 그때그때 필요한 만큼의 병렬 워커다. role(architect/backend/reviewer/…)은 *선택적 힌트*이며, 기본 sub-agent role은 범용 `worker`. 병렬 sub-agent는 worktree per agent(§5)로 격리하고 결과를 병합한다. |
| 16 | **sub-agent 컨텍스트 = lean brief + self-served depth.** main은 sub-agent에 *focused brief*(sub-task + `file:line` 포인터 + 제약 + 성공 기준)만 주고 대화 컨텍스트를 통째로 덤프하지 않는다. sub-agent는 깊은 코드베이스 지식을 **kodex 지식 그래프**에서 스스로 길어온다 — 내장 role의 `allowed_tools`에 `mcp__kodex` 포함(읽기 `recall`/`query` + 쓰기 `learn`, 사용자 결정). main은 *scope·intent*를, sub-agent는 *detail*을 담당해 모든 패널의 컨텍스트가 lean하게 유지된다. kodex는 사용자 글로벌 MCP 서버이며 `roles.toml`로 교체·제거 가능. |

본 결정은 v0에서는 변경 금지. v1 이후 재논의.

---

## 1. 시스템 다이어그램

```
        사용자
          │  키 입력 (caucus 풀스크린 TUI)
          ▼
┌──────────────────────────────────────────────────────────┐
│  caucus  (장기 실행 멀티플렉서 프로세스)                     │
│                                                            │
│  ┌──────────┬───────────┬──────────┬──────────┐            │
│  │ main     │ worker    │ worker   │ worker   │  ← 패널 =   │
│  │ (claude) │ (claude)  │ (codex)  │ (claude) │    agent,   │
│  └──────────┴───────────┴──────────┴──────────┘    PTY 1개씩 │
│       │           ▲           ▲          ▲                 │
│       │ MCP 툴 호출 │           │          │                 │
│       ▼           │ send_keys / ctrl_c / read_panel        │
│  ┌─────────────────────────────────────────┐               │
│  │ caucus 코어                               │               │
│  │  pty/    portable-pty 래퍼 (패널별 PTY)    │               │
│  │  term/   vte 기반 grid (Perform 구현)      │               │
│  │  render/ ratatui 패널 레이아웃·드로잉      │               │
│  │  input/  키 라우팅 (Ctrl-A 프리픽스 키맵)   │               │
│  │  mcp/    main worker용 MCP 서버            │               │
│  │  hook 소켓 ◄── 각 agent의 Claude Stop hook  │               │
│  └─────────────────────────────────────────┘               │
│                                                            │
│  agent/manifest · worktree/ · role/ · config/  (구 모델에서  │
│  유지되는 인프라)                                            │
└──────────────────────────────────────────────────────────┘

main worker는 (별도로) Notion MCP·kodex MCP를 자기 MCP 툴박스로 직접 호출 —
caucus 코어는 외부 API를 호출하지 않는다.
```

핵심 분리: **caucus 코어는 프레임**(PTY·grid·렌더·입력 라우팅·MCP 서버),
**main worker는 지능**(사용자 명령 해석·작업 분해·sub-agent 패널 제어·외부
sync). 사용자는 main worker 패널과 대화하고, main worker는 작업을 직접
처리하거나 MCP 툴로 sub-agent 패널을 띄워 분배·관리·병합한다.

---

## 2. 용어집

| 용어 | 의미 |
|---|---|
| **Session** | caucus 멀티플렉서 한 인스턴스. 한 주제를 두고 도는 패널들의 집합. |
| **Panel** | caucus 화면의 한 칸 = PTY 1개 + vte grid + 렌더 영역. tmux/zellij의 pane에 해당. |
| **Agent** | 한 Panel에서 도는 `claude` / `codex` CLI 프로세스. 한 Role의 한 인스턴스. |
| **Role** | main / worker / architect / backend / reviewer 등. system prompt + tool allowlist + 기본 `model`·`agent_cli` 정의. |
| **Main worker** | caucus 패널 중 하나에서 도는 주(主) Claude Code 에이전트. 사용자가 직접 대화한다. 간단한 일은 자기 패널에서 직접 처리하고, 병렬화 이득이 있는 일은 MCP 툴로 sub-agent 패널을 띄워 분배·관리·병합한다. 구 'CEO'를 대체. |
| **Sub-agent** | main worker가 `spawn_role`로 띄운 워커 패널. 기본 role은 범용 `worker`이고 specialist role은 선택적 힌트(§0 #15). |
| **Grid** | 한 패널의 vte-파싱된 화면 상태(셀 매트릭스 + 스크롤백). |
| **Turn signal** | agent가 한 턴을 마쳤다는 신호. Claude `Stop` hook이 caucus 소켓에 post. |
| **Round** | main worker가 여러 패널에 같은 안건을 라이브로 던지고 각 패널의 turn signal로 완료를 판정하는 한 묶음. |
| **Manifest** | 한 agent의 LaneEvent 타임라인 + derived_state + commit_provenance 영속화. |
| **Lane** | 한 agent의 작업 흐름. claw-code 용어 차용. |
| **MCP 서버** | caucus가 main worker에게 노출하는 제어 인터페이스 — 21개 툴(`send_keys` / `send_key` / `broadcast` / `ctrl_c` / `read_panel` / `spawn_role` / `kill_panel` / `restart_panel` / `list_panels` / `list_hosts` / `queue_tasks` / `collect_workers` / `stop_watching` / `read_menu` / `select_option` / `wait` / `delegate` / `task_reply` / `task_cancel` / `task_get` / `task_list`). |
| **Session record** | 한 세션의 패널 roster 영속 스냅샷(`.caucus/sessions/<id>/session.json`). `caucus resume`가 이를 읽어 패널을 재생성. |

---

## 3. Session & Panel 상태머신

caucus는 장기 실행 프로세스다. Session = 그 프로세스가 들고 있는 패널 집합. 라이브
모델에서 "분해 / 병렬 실행 / 병합"은 CLI 전이가 아니라 main worker의 판단으로
흐르므로, 비동기 회의 모델의 무거운 상태머신은 사라진다.

**Session 상태** — 단순히 둘:

```
[active] ─────────────────────────────► [closed]
   패널 spawn/kill · 워커 감시 · 실행이       모든 패널 종료 또는
   전부 이 안에서 일어남                      사용자가 caucus 종료
```

진짜 lifecycle은 **Panel(=Agent) 단위**에 있다:

```
[spawning] ──► [working] ⇄ [idle] ──► [exited]
                       turn signal로 토글
                 (어느 상태에서든 exited로 갈 수 있다)
```

`spawning`은 CLI가 bracketed paste(`CSI ?2004h`)를 켜는 순간 `idle`로 끝난다 —
그때부터 send의 paste와 따로 쓰는 Enter가 제출된다(§7.11 입력 lane). 첫 출력 바이트는 그
신호가 아니다: boot 중에 쓴 입력의 tty echo일 수 있고, `?2004h` 전에 쓴 `\r`은
유실된다(Claude Code는 첫 바이트 ~0.14 s 뒤에 `?2004h`를 낸다).

coarse 상태에 `blocked`는 없다. 권한 프롬프트나 chooser에 멈춘 패널은 turn
signal을 아예 내지 않으므로 여기서는 `working` 그대로고, caucus는 읽는 시점에
grid를 훑어(`term::prompt_scan` → `overlay_blocked_state`) main worker가 보는
`derived_state`에 `blocked_permission_prompt` / `awaiting_selection`으로
얹는다(§8.3). 차단은 그 grid 파생 표면 하나에만 산다.

worktree 실행은 패널의 한 속성(`worktree_path`)일 뿐 별도 상태가 아니다.

**불변식**: Session 상태 전이는 `session::state::transition()`, Panel 상태 전이는
`panel::lifecycle::transition()` 단일 owner만 수행. 다른 모듈은 이벤트를 emit하고
소비자가 transition을 호출한다.

### 3.1 세션 영속화 & resume

caucus 세션은 본래 휘발성이다 — caucus가 종료되면 agent 프로세스도 죽는다.
agent별 manifest는 `agents/`에 남지만, *roster*(어떤 role이 어떤 순서로,
어떤 CLI/model/worktree/대화-id로 떠 있었나)를 기술하는 단일 파일은 없었다.
**Session record**가 그 파일이다 — `session::record::SessionRecord`.

[`crate::session::Multiplexer`]는 패널 roster가 바뀔 때마다
`.caucus/sessions/<session_id>/session.json`을 원자적으로 쓴다. 레코드에는
세션 id·topic·repo 경로·생성 시각·레이아웃 모드·`--roles-file` 경로(§6, 있으면)·`--sock` 경로(§10.3,
있으면), 그리고 패널별로
role·`agent_cli`·`model`·`label`·정렬 인덱스·worktree 브랜치·Claude 대화 id가 담긴다.

`caucus resume <session_id>`는 그 레코드를 읽어 패널을 재생성한다 — worktree
브랜치에 worktree를 다시 attach하고(`worktree::manager::attach`), Claude 대화는
`claude --resume <id>`로 이어붙인다. `caucus sessions`는 `.caucus/sessions/*/`를
스캔해 resume 가능한 레코드를 최신순으로 나열한다(§10).

---

## 4. 워커 감시 프로토콜 (라이브)

main worker가 sub-agent 패널에 sub-task를 라이브로 던지면, caucus가 그 패널을
**자동으로 감시**하고 turn signal로 완료를 감지해 그 워커 하나의 결과를 main에
push한다. 라운드라는 묶음도, 파일 안건도, `response-*.md` 수집도 없다 — 워커
단위다.

```
1. main worker가 MCP 툴 호출 — 작업을 sub-task로 분해해 병렬 분배하고
   자기 턴을 닫는다:
     broadcast(panels=[<worker-1>,<worker-2>,<worker-3>], text="<공통 안건>", enter=true)
     (패널별로 다른 sub-task면 send_keys를 패널마다)
   caucus가 프롬프트를 전달한 sub-panel은 **그 순간 자동으로 감시 대상**이 된다
   (`arm_worker_watch`) — 등록 단계가 없다. `send_keys`에 `watch: false`를 준 send만
   예외다(§10.3). 워커 하나에 옵션이나 후속 task 큐가
   필요할 때만 queue_tasks를 덧붙인다:
     queue_tasks(panel=<worker>, tasks=[후속 task,...])                    — 아래 **백로그**
     queue_tasks(panel=<worker>, selection_hints={prefer:[...],avoid:[...]}) — 아래 **선택 힌트**
   queue_tasks는 이미 armed된 그 패널의 watch를 **설정**할 뿐 새로 만들지 않는다
   (패널당 watch는 항상 하나 — I-10이 원장 없이 성립하는 이유). 어느 쪽이든 main
   worker는 턴을 끝내고 자유로워진다.

2. 각 패널의 sub-agent가 작업 → 턴 종료 시 Claude Stop hook이 caucus 소켓에
   turn signal을 post (panel_id, last_message 포함, §7).

3. caucus가 turn signal 수신 → 해당 패널 manifest에 TurnCompleted LaneEvent
   append → derived_state를 idle로. caucus는 매 tick `poll_worker_watches`로
   **정착한(settle) 워커를 하나씩** 골라낸다 — 배리어 없이, 다른 워커를
   기다리지 않는다.

4. 워커가 정착하는 즉시 caucus가 **그 워커 하나의** 결과(read_mode 기본
   last_message, since_last_turn도 가능)로 **전체 보고서를
   `<session_root>/rounds/<panel-id>-<n>.md`에 spill**하고, 그 파일을
   가리키는 **압축 요약**(패널 한 줄 상태 + 최신 출력 teaser + 보고서 경로)만
   main worker 패널에 새 turn으로 주입한다 — pull-only MCP가 못 하는 caucus→main
   push다(§8.5). 최후미 워커를 기다리지 않으므로 워커는 정착하는 대로 배달되고,
   main이 바쁜 동안 정착한 워커들은 main이 idle이 되는 tick에 push 하나로 함께
   간다(push마다 main 턴이 열려 main 컨텍스트 전체를 다시 읽기 때문). 배달과
   함께 그 워커의 watch가 소진(제거)되므로 다시 배달될 수 없다(I-10). 전체 보고서를 통째로 PTY에 붙여 넣지 않는 이유: 패널 결과가 수백
   KB까지 가고, 그 크기의 단일 bracketed paste는 백엔드의 paste 처리 병리를
   건드린다. main worker는 teaser로 부족하면 보고서 파일을 Read한다. main worker가
   idle이고 사용자가 입력 중이 아닐 때 전달된다. 안전망: 턴이 안 끝난 패널의
   화면(grid generation)이 fallback_secs 동안 한 번도 바뀌지 않으면 "멈춘 것
   같다"는 중간 통지(결과 없음, 이번 턴의 마지막 note, 남은 큐 수)를 보낸다.
   화면이 계속 바뀌는 패널은 끝날 때까지 통지가 없고, 같은 침묵에는 한 번만
   알리며 화면이 다시 바뀌면 창이 새로 시작된다. watch와 백로그는 그대로 둔다.

5. main worker가 주입된 패널 결과를 받고 그 워커에 대해 판단:
     - 그 워커에 후속 작업 → 곧바로 send_keys. 프롬프트를 주는 순간 watch가
       **재무장**되므로, 다음 완료도 같은 방식으로 통지된다(등록 불필요) —
       instruct → finish → instruct 가 끊기지 않는 루프로 돈다
     - 병합 완료  → 결과를 종합해 사용자에게 보고
     - 막힘      → 사용자에게 보고
```

**워커 감시(standing watch)**: caucus가 프롬프트를 전달한 sub-panel은 전부
감시된다 — main이 준 일에는 항상 돌아올 길이 있다. watch는 배달로 소진되고 다음
프롬프트에 재무장한다. 이전에는 라운드가 배달과 함께 은퇴해서, main이 워커에게
다음 task를 보내도 다시 `register_round` 하지 않으면 그 워커가 깜깜해졌다 —
패널 단위 스트리밍을 넣은 뒤에도 라운드가 여전히 배리어처럼 느껴진 진짜 이유다.
그 뒤 라운드 객체 자체를 걷어내고 watch를 **패널 하나짜리**로 만들었다: 배달 =
watch 제거이므로 정확히-한-번이 원장 없이 구조적으로 성립한다.
arm 지점은 `note_prompt_delivered`(유일한 Idle→Working 소유자)라 모든 분배
경로(MCP `send_keys`, `broadcast`, 백로그 급여, 사람이 패널에 직접 입력)가
정확히 한 번 arm 한다. main 패널 자신과 이미 감시 중인 패널은 arm 되지 않는다.

**백로그(조기 완료 워커 연속)**: `queue_tasks(panel=<worker>, tasks=[...])`로 그
워커의 후속 task 큐를 채우면, watch는 패널이 idle이 될 때마다 큐의 다음 task를
워커에게 먹여(`feed_round_backlog`) 다시 Working으로 돌린다 — 일찍 끝난 워커가
놀지 않고 자기 백로그를 계속 처리한다. 패널이 watch에 대해 settle하는 건 idle이고
*큐까지 빈* 순간뿐이다(백로그 없는 패널은 첫 idle에 settle — 기존 단일 task 동작).
watch의 단일 owner `poll_worker_watch`가 매 tick 이 판정을 하며,
큐의 task를 보내기 직전(패널이 아직 idle일 때)과 패널이 최종 settle하는 순간에
막 끝난 턴의 출력을 `read_mode`로 캡처해 latch한다(**Invariant I-9**) — 전달
보고서가 마지막 턴만이 아니라 모든 task 산출물을 담도록, 그리고 배달 시점에
패널을 다시 읽지 않도록. 전달 시에는 캡처분이 `### task N` 섹션으로 main에
주입된다(단일 task면 헤더 없이 기존과 동일). 정체 경보 중간 통지는 본문이 없다 —
끝낸 task들의 본문은 최종 배달에 한 번만 실리고, 모든 읽기는 watch의 `turn_start`
마크 이후로만 하므로 이전 턴의 메시지가 이번 턴의 결과로 나갈 수 없다.

**pull 경로와 감시 중단**: 정상 흐름은 워커에게 일을 주고 턴을 닫은 뒤 caucus의
완료 push를 기다리는 것이다 — 그게 더 싸고, 감시는 자동이라 등록 없이도 성립한다.
배달은 **워커 단위 스트리밍**이다: 배리어 없이 각 워커가 정착하는 즉시 배달 대상이
되므로 main은 최후미 워커를 기다리지 않는다. main이 바쁜 동안 정착한 워커들은 main이
idle이 될 때 push 하나로 함께 도착한다(**Invariant I-10**). 다만 push는 main 패널이 idle일 때만
착지하므로(즉 main이 턴을 끝낸 뒤에만), 턴 안에서 기다리는 main은 영원히 못 받는다.
그래서 `collect_workers`가 **pull 경로**로 존재한다: 인자 없이 준비된 워커를 모두
스트림으로 반환하고(그 watch들을 소진), 남은 워커는 상태 텍스트(working / draining
backlog / settled, 남은 백로그 수, 정체 경보까지 남은 무변화 초)로 보고하며 계속
감시한다. 감시를 끊고 싶으면 `stop_watching(panel=<worker>)` — caucus가 그 워커의
백로그 급여와 결과 전달을 멈춘다; 패널은 건드리지 않아 진행 중 작업은 계속 돌고,
다음 프롬프트가 watch를 다시 무장시킨다.

**턴 계약(완료 신호의 전제)**: caucus가 패널의 완료를 아는 유일한 신호는 백엔드의
turn-completion hook — 즉 **턴의 끝**이다. I-9에 따라 watch는 바로 그 순간 패널의
결과를 latch하므로, 턴을 끝내는 것은 "작업이 끝났다"는 주장이다. 이 신호는 에이전트의
턴 규율만큼만 정확하다: 긴 명령을 백그라운드 셸에 던지고 턴을 끝내거나, 그 셸을 턴을
넘겨 가며 폴링하는 wait-loop를 걸면, 작업이 도는 중에 "완료"를 신고하는 셈이고 caucus는
반쯤 된 결과를 캡처한다. 나중에 셸이 끝나면 CLI가 caucus가 준 적 없는 턴을 스스로
시작하는데, 그 출력은 어느 배달에도 속하지 않는다. 그래서 모든 sub-agent의 시스템
프롬프트에 턴 계약(`role::prompt::SUBAGENT_TURN_CONTRACT` — 작업이 도는 채로 턴을 끝내지
말 것, 긴 명령은 foreground에서 기다릴 것, 한 턴에 못 끝내면 조용히 남겨 두지 말고 텍스트로
보고하고 턴을 끝낼 것)이 덧붙는다(`agent::spawn::build_command`). main worker는 예외 —
main은 settle하는 쪽이 아니라 결과를 *받는* 쪽이다.

**선택 프롬프트 엣지**: 감시 중인 sub-agent가 턴을 끝내지 않고 대화형
선택 메뉴에서 멈추면 turn signal이 안 와 그 워커가 settle하지
못한다 — 그대로 두면 화면이 fallback_secs 동안 멈춰 정체 경보가 날 때까지 아무
소식이 없다. 모델 주도 메뉴는 spawn에서
원천 차단한다: 모든 sub-agent는 claude 백엔드에 `--disallowedTools
AskUserQuestion`이 걸리고, 양 백엔드의 시스템 프롬프트에 질문 계약
(`role::prompt::SUBAGENT_QUESTION_CONTRACT` — 질문을 텍스트로 쓰고 턴을 끝내면
main이 배달 보고서에서 읽고 답한다)이 덧붙는다(`agent::spawn::build_command`).
그래도 메뉴가 뜨는 경우 — plan-mode 승인, codex 승인 프롬프트 등 하네스가
그리는 chooser — 를 위해 감지 경로가 fallback으로 남는다: caucus는 매 tick
`poll_round_blocked_panels`로 감시 중인 패널이 멈춘 프롬프트를 감지해 main worker에
push 알림을 보낸다(완료 push와 같은 idle·quiet 게이트, tick당 1건). 감지
대상은 선택 메뉴(`scan_menu`)뿐 아니라 tool/shell이 띄운 raw `[y/n]`
프롬프트(`scan_yes_no_prompt`)까지다 — 둘 다 Stop hook이 안 떠 패널이 `Working`에
묶이고 워커가 settle하지 못하는 같은 부류이기 때문이다. main은 메뉴면
`read_menu`/`select_option`으로, `[y/n]`이면 `send_keys`로 답해 패널을 풀어 준다 —
§8.3.

**선택 힌트(방향 메뉴 자동 응답)**: 위 감지·push는 main을 깨운다 —
`dangerously-skip-permissions` 환경에선 permission 프롬프트가 사라져 남는 방해의
대부분이 이 "방향 선택" 메뉴다. `queue_tasks`에
`selection_hints={prefer:[...], avoid:[...]}`(워커당 단일 키워드 세트)를 함께
넘기면, 그 패널에 선택 메뉴가 떴을 때 caucus가 옵션 라벨을 키워드로 매칭해
(ASCII 대소문자 무시 부분일치; prefer 1개 이상 포함 — 빈 prefer는 전체 통과 — AND
avoid 0개) **유일하게 하나로 좁혀질 때만** 그 옵션을 `select_option`으로 직접 골라
준다 — push 알림 없이(`resolve_selection`). 0개·복수 매치, 또는 raw `[y/n]`
프롬프트는 위 notice 경로로 그대로 escalate한다. 좁혀진 불변식은 "caucus는 main이
사전승인하지 않은 프롬프트를 자동 응답하지 않으며, 힌트가 단 하나의 옵션으로 좁힐
때만 응답한다". 자동 응답은 서브 패널만 구동하므로 main idle 게이트와 무관하고
(tick당 여러 패널 가능), 같은 메뉴를 sub-agent가 리드로우하기 전에 다시 구동하지
않도록 메뉴 시그니처로 dedup한다(`auto_answered`). 투명성: 자동 응답한 포크는
전달 보고서·요약 머리에 `caucus auto-answered N selection menu(s)` 한 줄로 기록돼
main이 어떤 방향을 택했는지 본다 — 추가 방해 없이(`push_auto_answers`).

라이브 모델에는 `max_rounds` 같은 강제 캡이 없다 — main worker가 자기 토큰
예산(§0 #12)에 맞춰 워커를 몇 번 돌릴지 스스로 판단한다.

**순차 의존**이 필요하면 main worker가 선행 패널에 `send_keys` → 완료 push를 받은
뒤 후행 패널에 `send_keys` 하면 된다. 감시는 자동이므로 등록도, `--lead` 메커니즘도
필요 없다.

---

## 5. 실행 단계

코드를 실제로 쓰는 단계. 병렬 sub-agent는 worktree per agent로 격리한다(§0 #15).

```
1. main worker가 MCP 툴 호출 — 병렬 sub-agent를 띄움:
     spawn_role(role="worker", worktree=true, model="sonnet")
   → caucus가:
     - <repo>/.caucus/worktrees/<session>-worker-NN/ worktree 생성
     - 그 worktree를 cwd로 새 패널 spawn (agent_cli = claude/codex)
     - 레이아웃 reflow
     → 응답: {panel_id, worktree_path}

2. main worker가 send_keys로 sub-task를 지시. sub-agent가 코드 작성 + 커밋.
   턴 종료 시 turn signal (last_message에 git log 포함 가능).

3. caucus가 turn signal의 last_message에서 commit SHA를 추출
   (`provenance::extract_commit_sha`) → manifest의 commit_provenance에 기록.

4. main worker 판단:
     - 통과 → worktree 결과를 병합하고 사용자에게 브랜치명 보고
              (caucus는 자동 머지 안 함)
     - 폐기 → kill_panel(panel_id) → caucus가 worktree를 cleanup 큐에 enqueue
```

**worktree 정리**: `kill_panel`이 worktree 패널을 죽이면 `worktree::cleanup::enqueue()`로
직렬 큐에 들어간다. UI를 막지 않는다.

caucus는 머지를 자동 수행하지 않는다 — 사람의 결정이다. main worker는 worktree
브랜치명을 사용자에게 알리고, 사용자가 준비되면 머지한다.

---

## 6. Role 정의

`~/.caucus/roles.toml` (전역):

```toml
[roles.main]
description = "Main worker. Talks to the user, does small work itself, spawns sub-agents for parallel work"
allowed_tools = ["Read", "Glob", "Grep", "Edit", "Write", "Bash", "TodoWrite", "WebFetch", "WebSearch"]
permission_mode = "default"
system_prompt_template = "roles/main.md"
agent_cli = "claude"
model = "opus"

[roles.worker]
description = "Generic sub-agent. The default parallel worker spawned by the main worker"
allowed_tools = ["Read", "Glob", "Grep", "Edit", "Write", "Bash", "TodoWrite"]
permission_mode = "acceptEdits"
system_prompt_template = "roles/worker.md"
agent_cli = "claude"
model = "sonnet"

[roles.architect]
description = "Designs the approach, decomposes tasks, no code edits"
allowed_tools = ["Read", "Glob", "Grep", "WebFetch", "WebSearch", "TodoWrite"]
permission_mode = "plan"
system_prompt_template = "roles/architect.md"
agent_cli = "claude"             # claude | codex  (생략 시 claude)
model = "opus"                   # CLI tier alias 또는 pinned 버전 (생략 시 CLI 기본)

[roles.backend]
description = "Implements changes. Has full file edit + bash."
allowed_tools = ["Read", "Glob", "Grep", "Edit", "Write", "Bash", "TodoWrite"]
permission_mode = "acceptEdits"
system_prompt_template = "roles/backend.md"
agent_cli = "claude"
model = "sonnet"

[roles.reviewer]
description = "Reads only. Critiques approach + code."
allowed_tools = ["Read", "Glob", "Grep", "Bash"]   # Bash는 cargo check 등을 위해
permission_mode = "default"
system_prompt_template = "roles/reviewer.md"
agent_cli = "claude"
model = "opus"

[roles.serious-reviewer]
description = "Adversarial second-opinion reviewer on a different model."
allowed_tools = ["Read", "Glob", "Grep", "Bash"]
permission_mode = "default"
system_prompt_template = "roles/serious-reviewer.md"
agent_cli = "codex"              # claude가 막히거나 rubber-stamp할 때 다른 모델로 반론
```

`main`은 사용자가 직접 대화하는 오케스트레이터 패널이고, `worker`는 main worker가
병렬 작업을 위해 띄우는 **기본 sub-agent**다(§0 #15). 나머지 role(architect /
backend / reviewer / qa / scribe / serious-reviewer)은 *선택적 specialist 힌트*로
남는다 — sub-task가 명확히 그 전문성을 요구할 때만 쓴다.

**Role은 닫힌 집합이 아니다 — free-form label이다.** `spawn_role`의 `role`은
자유 문자열이다. 위 preset 이름이면 그 preset의 spec(tool allowlist /
permission mode)을 재사용하고, 그 외의 어떤 label이든 generic `worker` defaults
위에 그 label로 만든 ad-hoc role이 된다(`spawn_panel_inner` →
`generic_role_spec`). 그래서 main worker는 고정 roster에 묶이지 않고 즉석에서
role을 만들어 낸다 — 이름을 붙이고, inline `prompt`로 지시문을 직접 쓰고,
model·backend를 스스로 고른다. 알 수 없는 role 이름은 더 이상 에러가 아니다
(generic worker로 뜬다). `spawn_role(prompt=…)`로 넘긴 inline `prompt`는 그
role의 system prompt가 되어 template을 대체한다(없으면 spec의 template을 해석).

**label.** `spawn_role(label=…)`은 부르는 쪽이 패널에 붙이는 이름이다. caucus에게는 불투명한
문자열이라 해석하지 않고, 패널의 manifest와 session record에 두어 `caucus resume`·`restart_panel`·
sub-host 복귀 뒤에도 같은 패널(lane)에 남긴다. `list_panels` 행(그러므로 `panel_updated`)과 lane
event 줄에 실린다 — 한 role의 패널 여럿을 가르는 것이 이것이다. role을 바꾸지 않으므로 닫힌 role
집합도 받는다.

`agent_cli` 미지정 시 `claude`. `model` 미지정 시 해당 CLI 기본. main worker는
`spawn_role` 호출 시 role의 기본 `model`·`agent_cli`를 무시하고 자체 판단으로
덮어쓸 수 있다(§0 #9) — 예: 같은 `worker` role을 교차검증엔 `codex`로, 또는
어려운 작업은 `opus`로.

`<repo>/.caucus/roles.toml`로 프로젝트별 오버라이드 가능. 같은 role 이름이면 프로젝트가 우선.

**roles 파일 (`caucus --roles-file <file>`).** 주면 role은 embedded preset 위에 그 파일 하나에서
온다 — `~/.caucus/roles.toml`과 `<repo>/.caucus/roles.toml`은 읽지 않는다(`settings.toml`·
`hosts.toml`은 그대로 레이어링). 형식은 roles.toml과 같고(`main`·`closed` 포함), 레이어와 달리 파일이
없으면 로드 오류다. 그 안의 상대 경로 `mcp_config`·`system_prompt_template`은 cwd나 repo가 아니라
파일이 있는 디렉터리 기준으로 로드 때 절대 경로가 된다(`RolesConfig::load_file`). 단, 내장 template
이름(`roles/worker.md` 등)은 그대로 내장이다. 파일 경로는 절대 경로로 `Config::roles_file`과 session
record에 남고, `caucus resume`은 `--roles-file`을 다시 주지 않으면 그 파일을, 주면 새 파일을 쓴다.
빔라인 게이트는 시작할 때 이 파일을 만들어 caucus를 그 위에서 띄운다. 기존 `--roles`는 기동 roster(role
이름 목록)이고 이 옵션과 별개다.

**main 패널 role.** roles.toml 최상위 `main = "<role>"`이 main worker 패널의 role을
정한다(기본 `main`). 정의되지 않은 role이면 config 로드 에러다. 프로젝트 값이 전역 값을
대체한다.

**닫힌 role 집합 (opt-in).** roles.toml 최상위에 `closed = ["main", "bl-daq", …]`를 두면
레지스트리가 그 role만 담는다(`RoleRegistry::configured`) — 이름 없는 embedded preset도
빠진다. 이때 모든 spawn은 `RoleRegistry::admit`에서 미등록 label, inline `prompt`,
role과 다른 `model`·`agent_cli`를 거부한다(같은 값은 role을 바꾸지 않으므로 통과).
판정 지점은 모든 spawn 경로가 지나는 `spawn_panel_inner` 하나이고, `spawn_role(worktree=true)`는
거부될 role로 worktree를 만들지 않도록 worktree 생성 전에 같은 판정을 먼저 받는다. 기록된
패널을 다시 띄울 때(`caucus resume`, restart, sub-host 복귀) 닫힌 집합에서는 기록된
`model`·`agent_cli`가 아니라 role의 지금 spec을 쓴다(`relaunch_plan`) — override가 없으니
기록은 spawn 당시의 spec일 뿐이고, 그 뒤 role을 고쳤다고 패널이 거부되면 안 된다. 대화를 잇는
것(`--resume`)은 다시 띄울 backend가 claude일 때뿐이다 — 다른 backend로 바뀌었으면 새로 시작하므로,
Task도 이어진 것으로 치지 않고 지시를 다시 보낸다. 목록의
이름은 모두 정의돼 있어야 하고 main 패널 role(위 `main`)을 포함해야 한다(아니면 config 로드
에러) — 예: `main = "bl-main"`, `closed = ["bl-main", "bl-daq", "bl-proc"]`. `closed`는 레이어 단위로 통째 바뀐다 — 프로젝트 목록이 전역 목록을 대체한다. 없으면
지금처럼 free-form이다.

**튜너블 — `settings.toml`의 `[settings]` 테이블.** 스크롤백 깊이·감시 fallback
기본값·캡처 한도 등 예전엔 하드코딩이던 값을 `~/.caucus/settings.toml`(전역) +
`<repo>/.caucus/settings.toml`(프로젝트, 우선)로 노출한다. roles.toml과 동일한
레이어링: 키별로 미설정이면 아래 레이어로, 끝내 컴파일된 기본값(예전 상수)으로
떨어진다.

```toml
[settings]
scrollback_lines        = 10000  # 패널별 스크롤백 깊이(행)
round_fallback_secs     = 600    # 워커 정체 경보까지의 화면 무변화 창 기본값([1, 3600]로 clamp)
capture_turn_limit      = 64     # 패널당 메모리에 유지하는 닫힌 턴 수
capture_open_turn_bytes = 4194304 # 열린(진행 중) 턴 하나의 메모리 바이트 상한
mouse                   = false  # 마우스 캡처: 기본 off면 터미널 네이티브 드래그-선택/복사 유지,
                                 # on이면 스크롤 휠이 caucus 페이저를 연다(스크롤백)
prefix                  = "a"    # 예약 prefix 키(Ctrl-<letter>). --prefix/CAUCUS_PREFIX가
                                 # 우선하고, 미설정이면 기본 Ctrl-A — 단 바깥 tmux의
                                 # prefix가 Ctrl-A면 Ctrl-B로 자동 회피(input::effective_prefix)
layout                  = "tiled" # 패널 배치 모드(§9.2). tiled(기본)/even-horizontal/
                                 # even-vertical/main-vertical. fresh 세션에만 적용되고
                                 # resume 세션은 저장된 모드를 복원한다
```

`[settings]` 안의 오탈자 키는 무시되지 않고 거부된다(로드 에러).

**`allowed_tools`에 `Task`를 넣지 않는다(§0 #13).** agent가 자기 세션 안에서
보이지 않는 sub-agent를 띄우면 caucus가 관찰할 수 없다. 모든 sub-agent는
패널이어야 하므로, 위임은 main worker가 `spawn_role`로 새 패널을 만들어 수행한다.
`caucus doctor`는 role 정의에 `Task`가 있으면 경고한다.

**권한 정책 — 모든 패널은 승인 프롬프트를 건너뛴다 (구조적).**
**모든** 패널(`main` 포함, 모든 sub-agent)은 백엔드의 *승인 프롬프트 전체 건너뛰기*
플래그로 띄운다 — `claude --dangerously-skip-permissions`,
`codex --dangerously-bypass-approvals-and-sandbox`
(`spawn_panel_inner`가 `skip_permissions: true`를 하드코딩; 모든 spawn 경로가
이를 공유). 이것은 누락이 아니라 구조적 선택이다: caucus 패널은 백그라운드의
비대화형 PTY이므로 "이 edit/command 허용?" 같은 대화형 프롬프트에 **답할 주체가
없다** — 답을 받지 못한 프롬프트는 turn을 무한정 멈추고, 사용자도 main worker도
in-band로 응답할 길이 없다(이것이 정확히 caucus가 피하려는 stall이다).

따라서:

- **`allowed_tools`는 경계가 아니다.** claude `--allowedTools`는 "프롬프트 없이
  실행할 tool" 목록이라, 모든 프롬프트를 건너뛰는 패널에선 아무것도 막지 않는다 —
  `Edit`/`Write`/`Bash`가 `allowed_tools`에 없는 내장 `reviewer`도 그 tool을 쓸 수
  있다. tool을 *빼앗는* 것은 role의 선택 필드다:
  - `tools = [...]` → `claude --tools <csv>`: agent가 가진 built-in tool 전체. `[]`는
    `--tools ""`(built-in 없음). 생략하면 플래그 없음(CLI 기본 집합).
  - `mcp_config = "<path>"` → `claude --mcp-config <path>`: repo root 기준 상대 경로
    (절대 경로 가능). spawn 시 파일이 없으면 spawn 에러, sub-host에서는 거부(이
    호스트의 파일이므로). main 패널에선 caucus 서버 config와 같은 `--mcp-config`
    뒤에 붙는다.
  - `strict_mcp_config = true` → `claude --strict-mcp-config`: `--mcp-config` 외의
    사용자·프로젝트 MCP 설정을 무시.
  - sub-agent의 `--disallowedTools AskUserQuestion`은 그대로 붙는다. `Task`는
    `tools`에서도 제거된다(I-7). codex에는 대응 플래그가 없으므로 이 필드 중 하나라도
    둔 role은 codex로 spawn되지 않는다(role 자체의 `agent_cli`든 override든 spawn 에러).
  - 내장 role은 이 필드를 두지 않으므로 argv가 이전과 같다.
  - `reports_via = "shell"`(기본) | `"tool:<name>"`: 패널이 caucus에 보고하는 길(§13.7).
    shell이 없는 role(예: `blgate` MCP 하나만 보는 빔라인 역할)은 `"tool:task_update"`처럼
    그 도구를 적는다. 그런 role에는 task contract와 리마인더가 그 도구를 말하고, note
    contract(`caucus signal note`)는 붙지 않는다. 다른 값은 roles.toml 로드 오류다.
- **`permission_mode`는 여기서 승인 게이트가 아니다.** claude에는 여전히
  `--permission-mode`로 전달되어 *행동* 효과는 남지만(특히 `plan`은 편집보다 계획
  우선), skip 플래그 위에 확인 단계를 더하지 않는다. `default` role도 허용된
  동작 전에 사용자 승인을 기다리지 않는다.
- **codex 패널은 샌드박스 없이 돈다.** bypass 플래그가 codex의 파일시스템/네트워크
  샌드박스를 완전히 끈다. `permission_mode`→`--sandbox` 매핑(`codex_args`의
  else 가지)은 비프로덕션 fallback이다 — skip 플래그가 꺼졌을 때만 적용되는데
  라이브 spawn 경로는 그런 적이 없다.

요지: caucus는 *신뢰하는* 저장소에서 돌리고, role의 `tools`/`mcp_config`/
`strict_mcp_config`(+ execute-phase role의 패널별 worktree 격리)를 경계로 삼는다.
동작별 human-in-the-loop 확인은 없다.

### 6.1 System prompt template (claw-code 4-제약 + role-specific)

`roles/reviewer.md` 예:

```markdown
You are a `reviewer` sub-agent in a caucus session.

# Universal constraints (claw-code subagent scaffolding)
- Work only on the delegated task.
- Use only the tools available to you.
- Do not ask the user questions; if blocked, state your block reason and end your turn.
- Finish with a concise result.

# Role-specific
- You may NOT write or edit code. You may read, search, and run `cargo check` /
  `cargo test --no-run` to validate compilability.
- Reply in your own terminal — the main worker reads your panel directly (no response file).
  Structure your review as:
  - Findings (numbered list, file:line citations)
  - Risks (each with severity: blocker / high / medium / low)
  - Recommendation: (approve | request_changes | block)
  - Open questions for the main worker
- If you find an issue, cite the anchor pattern (rg regex) so others can audit the
  rest of the codebase per the CLAUDE.md "Fixes from reported defects" rule.
```

`roles/main.md`, `roles/worker.md`, `roles/architect.md` 등도 같은 패턴.
role-specific 가이드만 다름. 응답이 *자기 터미널*로 간다는 점이 구 모델(response
파일)과의 핵심 차이다 — main worker가 `read_panel`로 직접 읽는다.

**구현 노트.** system prompt는 inline `prompt`(free-form role)거나, 없으면
`crate::role::prompt::resolve`로 해석한 template 텍스트다. claude는
`--append-system-prompt <text>`로 주입한다(claude 기본 system prompt에
*덧붙임*). 기본 role 8종은 바이너리에 임베드(`include_str!`)되어 설치형 caucus가
`roles/` 디렉터리 없이도 동작하고, 사용자 정의 template은 repo root 기준 파일에서
읽는다(누락 시 spawn 에러로 surface). **codex는 `--append-system-prompt` 플래그가
없어 `-c instructions=<text>` config override로 base instructions를 주입한다**
(`-c` 값은 TOML 파싱 실패 시 raw 문자열로 떨어지므로 여러 줄 markdown role
prompt도 그대로 들어간다, `agent::spawn::codex_args`).

**codex 디렉터리 트러스트 사전 승인.** codex는 어떤 디렉터리에서 처음 실행될 때
agent 턴 *전에* "Do you trust the contents of this directory?" 게이트를 띄운다.
caucus는 codex를 비대화형으로 구동하므로 이걸 답할 주체가 없어 패널이 멈춘다.
codex는 트러스트를 on-disk config(`$CODEX_HOME/config.toml`, 기본 `~/.codex/config.toml`)의
`[projects."<path>"] trust_level = "trusted"`에서만 읽고 — 런타임 `-c` override는
트러스트 결정에 **반영되지 않는다**(codex 0.133에서 검증: `-c`로는 게이트가 그대로
뜸). 따라서 caucus는 codex 패널 launch 직전, 그 패널의 cwd(realpath — codex가
canonical 경로로 매칭)에 대해 사용자가 "Yes"를 누를 때 codex가 쓰는 것과 동일한
항목을 config에 보장한다(`agent::codex_trust::ensure_trusted`,
`toml_edit`로 주석·다른 섹션 보존). best-effort이며 실패해도 spawn은 진행한다.

---

## 7. Turn-completion 신호 (Stop hook → 소켓)

agent가 한 턴을 마쳤음을 caucus가 *라이브로* 아는 메커니즘. 파일 sentinel +
폴링 watcher는 폐기됐다(§0 #5).

### 7.1 채널
caucus는 기동 시 unix domain socket을 연다:
`<repo>/.caucus/sessions/<session_id>/caucus.sock`. 패널을 spawn할 때 caucus는
그 agent 프로세스에 env를 주입한다 — `CAUCUS_SESSION_ID`, `CAUCUS_PANEL_ID`,
`CAUCUS_SOCK`, `CAUCUS_SESSION_DIR`, 그리고 그 패널을 띄운 caucus 바이너리의 절대
경로 `CAUCUS_BIN`(서브호스트 패널은 그 호스트 daemon의 것, §7.3).

주입과 함께 caucus는 패널 자식의 **터미널 신원**을 자기 것으로 바꾼다
(`pty::PtyCommand::to_builder`, 단일 소유자): 패널의 터미널은 caucus의 vte
grid이지 caucus가 떠 있는 바깥 터미널이 아니므로, `TERM=xterm-256color`(grid가
에뮬레이트하는 레퍼토리)를 설정하고 바깥 터미널의 신원·제어 변수(`COLORTERM`,
`TERM_PROGRAM`, `TERM_PROGRAM_VERSION`, `TMUX`, `TMUX_PANE`, `WEZTERM_PANE`,
`WEZTERM_UNIX_SOCKET`, `ITERM_SESSION_ID`)는 제거한다. 이로써 패널 환경은
caucus가 tmux 안에서 돌든 밖에서 돌든 구성상 동일하고, 패널 agent가 leaked
제어 핸들로 호스트 tmux/WezTerm 세션을 조작하는 경로도 닫힌다.

`CAUCUS_SESSION_DIR`는 세션 저장 루트 `<repo>/.caucus/sessions/<session_id>/`
(`Session::root_dir`)를 가리킨다 — 모든 패널이 닿을 수 있는 공유 경로다.
`worktree=true` 패널의 cwd는 격리된 워크트리라 다른 패널이 만든 파일이 보이지
않는데, 이 경로는 워크트리 밖이라 항상 공유된다. 그래서 패널 간 핸드오프
산출물(예: reviewer가 쓰고 fixer가 읽는 리뷰 문서)을 두는 자리로 쓴다.

### 7.2 작성 주체
**Claude `Stop` hook**. caucus는 이 hook을 `caucus init --install-hook`으로
설치한다 — Claude `~/.claude/settings.json`에 merge하고 `.bak` 백업을 남긴다.
ssh 서브호스트에서는 `caucus host bridge`가 연결될 때마다 같은 설치를 돌린다 —
hook이 이미 최신이면 settings.json은 건드리지 않고, 스크립트는 없거나 그 빌드가 받는
판보다 낮을 때만 쓴다(`HookScript::KeepCompatible`, §7.11): 그 머신의 다른 caucus
빌드가 쓴, 맞는 스크립트는 그대로 둔다. `caucus init --install-hook`은 사용자가
돌린 것이므로 언제나 이 빌드의 스크립트를 쓴다.
같은 설치가 `PostCompact` / `SessionStart` / `UserPromptSubmit` hook도 함께
wire한다 — 스크립트는 하나이고, 이벤트별 인자만 다르다 (§7.9, §7.11). 설치는 `HOOK_EVENTS`가 나열한
이벤트만 남기고, settings.json에 있는 **다른 모든** 이벤트의 caucus hook은
제거한다 — caucus가 은퇴시킨 이벤트(예: 미출시 빌드가 설치한 `PreCompact`)가
이제는 받지 않는 인자로 스크립트를 계속 호출하는 것을 막는다.

### 7.3 hook 스크립트
`caucus init --install-hook`이 만드는 `~/.claude/hooks/caucus-turn-signal`:

Stop hook은 `~/.claude/settings.json`에 **전역**으로 설치되므로, 그 command는
이 머신의 모든 Claude Code 세션에서 — 프로젝트를 가리지 않고 — 해석되어야
한다. 따라서 스크립트는 프로젝트와 무관한 고정 경로에 하나만 둔다. 스크립트
본문 역시 프로젝트 상태를 담지 않는다 (`CAUCUS_SOCK`을 env에서 읽고, 없으면
no-op).

과거에는 이 스크립트를 `<repo>/.caucus/bin/turn-signal`에 쓰고 전역 hook이 그
절대 경로를 가리켰다. 그 결과 전역 hook의 유효성이 특정 프로젝트의 `.caucus/`
존재 여부에 묶였다 — 그 프로젝트를 지우거나, 두 번째 프로젝트에서 `caucus init`을
한 번 더 돌리는 것만으로, 머신의 모든 Claude Code 세션이 exit 127로 죽는 Stop
hook을 실행하게 되어 어떤 패널도 신호를 보내지 못하고 어떤 round도 settle하지
않았다.

```sh
#!/bin/sh
# caucus-turn-signal v1
# CAUCUS_* env는 caucus가 패널 spawn 시 주입. Claude hook payload는 stdin JSON.
# $1은 hook 이벤트 인자: Stop 항목은 인자 없이(기본 stop), PostCompact/
# SessionStart 항목은 post-compact / session-start를 넘긴다 (§7.9),
# UserPromptSubmit 항목은 prompt-submit을 넘긴다 (§7.11).
kind="${1:-stop}"
# PATH에 caucus가 없으면 main이 이 호스트에 둔 사본을 쓴다.
command -v caucus >/dev/null 2>&1 || PATH="$HOME/.caucus/bin:$PATH"
if [ -n "$CAUCUS_SOCK" ]; then
  bin=caucus
  [ -x "$CAUCUS_BIN" ] && bin="$CAUCUS_BIN"
  "$bin" signal post \
    --sock    "$CAUCUS_SOCK" \
    --session "$CAUCUS_SESSION_ID" \
    --panel   "$CAUCUS_PANEL_ID" \
    --kind    "$kind"
elif command -v caucus >/dev/null 2>&1; then
  caucus signal post --discover --kind "$kind"
fi
exit 0
```

패널 안의 hook은 그 패널을 띄운 caucus(`CAUCUS_BIN`)로 post한다. 이름으로 찾은
`caucus`는 다른 설치일 수 있다: 이 머신에 구버전이 PATH에 있으면 그것은 모르는
kind(`prompt-submit`)를 clap 규칙대로 exit 2로 거부한다. 이름은 `CAUCUS_BIN`이
실행할 수 없을 때만 쓴다: 그것을 주입하기 전의 caucus가 띄운 패널(그 패널에는 그
이름이 자기를 띄운 판이다), 또는 그 바이너리가 사라진 패널. caucus는 그 경로를
프로세스가 시작할 때 `main`의 첫 동작으로 정한다(`running_caucus`) — 그 뒤 Linux의
`current_exe`는 그사이 교체된 바이너리를 `<path> (deleted)`로 답한다.

스크립트는 caucus가 무엇을 하든 0으로 끝난다. hook의 exit 2는 Stop을 막아 턴을
잇게 하고 prompt 제출을 막으며, 그 밖의 실패 코드는 사용자에게 오류로 보인다. 잃은
신호의 대가는 그 패널의 턴 추적뿐이고(lost-turn 재조정이 닫는다, §7.9), 막힌
prompt의 대가는 그 머신의 모든 Claude Code 세션이다.

env가 없으면 `--discover`로 fallback한다(§7.8) — env 부재가 "caucus 패널이
아니다"를 뜻하지 않기 때문이다(daemon re-host). 소켓이 어디 있는지는 바이너리만
안다: 스크립트가 소켓을 미리 찾으면 소켓 위치가 바뀔 때 그 소켓을 건너뛴다.
살아 있는 소켓이 없으면 post는 no-op이다. env가 없으니 패널을 띄운 caucus도 알 수
없어 이름으로 찾는다: PATH에 caucus가 없으면 main이 서브호스트에 두는
사본(`~/.caucus/bin/caucus`)을 쓰고, 그것도 없으면 조용히 끝난다.

`caucus signal post`는 stdin JSON에서 `last_message`를 추출해 소켓에 한 줄 JSON으로
쓴다. 파일도, 폴링도 없다 — caucus 실행 프로세스가 소켓 read로 즉시 수신한다.

### 7.4 turn signal 스키마

```json
{
  "session_id": "01HXX...",
  "panel_id": "01HXY...",
  "ts": "2026-05-16T14:23:01Z",
  "kind": "stop",
  "last_message": "Completed reviewer pass. 3 findings.",
  "transcript_path": "/home/user/.claude/projects/.../conv.jsonl",
  "raw_hook_payload": { "...": "..." }
}
```

`kind`: `stop | tool_blocked | error`.

`sends_taken`: Stop hook이 transcript에서 읽은, claude가 받아 돌린 caucus send의
id(§7.11) — 프롬프트 텍스트를 담은 `user` 기록과 턴에 흡수된 `queued_command`
attachment의 marker 줄에서. 하나도 없거나 읽지 못했으면 필드가 없다.

`fired_ns`: hook이 발화한 때, 그 머신의 monotonic clock(`signal::mono_ns`) 나노초 —
`caucus signal post`가 무엇을 읽기 전에 찍는다. 그 머신에서만 비교하고, 시각을 다른
머신으로 옮기지 않는다. 패널이 도는 머신의 PTY writer는 `\r`을 실은 쓰기마다 그 쓰기가
끝난 입력 offset(spawn부터 센 바이트)과, 쓰기가 시작한 시각과 끝난 시각을 같은 clock으로
찍어 두고(`pty::EnterLog`), 신호가 오면 그 머신이 `fired_ns` 전에 쓴 마지막 Enter의
offset을 답한다(`entered`). 어느 시각에 대는지는 hook 종류가 정한다
(`SignalEvent::enter_edge`): 로컬 커맨드가 끝나며 내는 hook(수동 `PostCompact`,
`clear`의 `SessionStart` — `LifecycleKind::ends_command`)은 그 커맨드의 Enter 자체가
쓰기가 끝나기 전에 일으킬 수 있으므로 시작 시각에, 다른 hook은 끝난 시각에 댄다 — 그래서
그 Enter를 쓰는 동안 발화한 앞 턴의 Stop은 그 뒤로 읽히지 않는다. 로컬 패널은 main이 `ingest_signal`에서, 서브호스트 패널은 그 daemon이
신호를 받을 때 정해 `DaemonFrame::Signal.entered`(링크 프로토콜 9)로 보낸다. main은
offset만 비교한다. 패널을 모르는 unbound 신호는 서브호스트에서 `entered`가 없다. 구버전
poster의 줄에는 `fired_ns`가 없다. lifecycle·unbound 신호도 같은 필드를 싣는다.

`transcript_path`는 hook payload의 동명 필드에서 `TurnSignal::now`가 승격한
값 — agent의 대화 전체가 담긴 JSONL 경로다. main worker는 `list_panels`로
이 경로를 얻어 터미널 스크래핑 없이 대화를 직접 읽는다. payload에 경로가
없으면(codex notify JSON에는 대응 필드가 없다) `null`이고, 구버전 `caucus`
바이너리가 보낸 라인에는 필드 자체가 없다(serde default로 `None`).

**Codex 백엔드**: 동등한 turn-completion hook이 있으면 같은 스크립트를
재사용한다. hook을 노출하지 않는 백엔드는 caucus가 grid 관찰(agent 프롬프트 복귀
패턴 매치)로 fallback한다 — §8.3. 휴리스틱이라 hook 경로보다 신뢰도가 낮다.

### 7.5 Mid-turn note (`caucus signal note`)

턴 종료 신호는 턴이 끝나야만 나온다 — 긴 턴은 그동안 침묵한다. sub-agent는
같은 신호 소켓으로 **턴을 끝내지 않고** 한 줄 노트를 보낼 수 있다:

```sh
caucus signal note --kind progress "sweep half done: 40/80 files"
```

`--sock`/`--session`/`--panel`은 spawn 시 주입된 `CAUCUS_*` env에서
기본값을 얻으므로 패널 안에서는 본문만 넘기면 된다. wire 스키마
(`AgentNote`):

```json
{
  "session_id": "01HXX...",
  "panel_id": "01HXY...",
  "ts": "2026-07-18T09:00:00Z",
  "kind": "progress",
  "body": "sweep half done: 40/80 files"
}
```

`kind`: `progress | artifact | question`. 소켓의 한 라인은 untagged
`SignalEvent`로 파싱된다 — turn signal과 note는 shape로 구분되며 충돌할 수
없다(`kind` 어휘가 서로소이고, `raw_hook_payload` vs `body`로 각자 상대에게
없는 필드를 요구한다). 따라서 기존 hook 라인은 변경 없이 그대로 파싱된다.
`caucus task update`의 줄(§13.7)은 `kind` 없이 `report`를 요구하므로 역시 겹치지 않는다.

수신(`Multiplexer::handle_note`)은:

- body를 2 KiB로 1회 cap(문자 경계, truncation 마커) — 노트는 타임라인의 한
  줄이지 payload 채널이 아니다. 산출물은 파일로 쓰고 경로를 노트한다.
- manifest에 `NoteRecorded` lane event를 기록하고(I-2), 최신 노트를
  `[kind] body` 스칼라(`last_note`)로 저장한다 — `list_panels`가 노출.
- **상태 전이는 없다**: 노트는 턴 중에 오므로 패널은 `Working`에 머문다.
- `question` 노트는 추가로 main worker에게 notice로 주입된다: bounded 큐
  (cap 32, drop-oldest)에 쌓이고, round 배달과 동일한 deliverability gate
  (main `Idle` + compose hold 없음, `main_deliverable`)에서 tick당 하나씩
  `send_keys`로 들어간다. main이 사라지면(패널 없음/`Exited`) 큐를 버린다 —
  round 배달과 같은 규칙. 같은 큐(`pending_notices`)에 `broadcast`의 send가
  답한 뒤에 실패한 것도 서는데, 그 notice는 main이 아니라 broadcast를 부른
  패널에게 간다(§7.11 입력 lane). 큐의 notice는 받을 패널을 하나씩 가지며, 패널마다
  tick당 하나씩 배달된다: main은 위 gate로, 다른 패널은 `Idle`이고 watch가 없고
  화면이 막히지 않았고 사용자가 그 패널에 치는 중이 아닐 때(`compose_quiet`). 받을 패널이 사라진 notice는 경고와 함께 버린다.
- notice의 안내 절은 **배달 시점의 패널 상태**를 보고한다. notice는 round
  push 뒤에서 main 턴 하나를 통째로 기다릴 수 있고(같은 push-per-tick 게이트),
  그 창에서 질문한 패널이 정착하거나 종료할 수 있다: `Working`이면 "mid-turn,
  입력은 큐잉된다", `Idle`이면 "턴이 끝났다 — 결과부터 확인하라, 답하면 새 턴이
  열린다", 소멸/`Exited`면 "패널이 종료됐다 — 질문이 그 이유를 설명할 수 있다".
  notice 자체는 억제하지 않는다: 질문이 이미 해소됐는지(main이 `last_note`를
  보고 선답했는지)는 caucus가 모르는 지식이다.
- notice는 hook-reply(§7.6)에도 실린다: main의 턴 경계에서 round 요약 뒤에
  큐 전체가 batch로 배달된다 — idle-push tick을 기다리는 main 턴 하나만큼의
  지연이 사라진다. idle-push 경로는 main이 reply 슬롯 없이 idle이 된 경우를
  위해 그대로 남는다.

shell로 보고하는(`reports_via = "shell"`, §6) 모든 sub-agent system prompt에는 note contract
(`role::prompt::SUBAGENT_NOTE_CONTRACT`)가 부착된다 — 도구로 보고하는 role은 `caucus signal`을 쓸 수
없으므로 빠진다. question contract
(막힌 질문은 턴을 끝내 round로 올린다)와의 역할 구분 포함: `question`
노트는 답을 기다리며 **계속 일할 수 있는** 질문에만 쓴다.

### 7.6 Hook-reply push — round 결과를 main Stop hook 응답으로

**문제**: caucus→main round push(§4)는 키스트로크 주입이라 main이 idle일 때만
착지한다. round가 main의 **턴 도중** 완료되면 main이 턴을 끝내고 idle이 될
때까지 기다린다 — compose race·livelock 인접 사례가 살던 창이다.

**해결**: main의 턴 경계에서 원자적으로 전달한다. Claude Stop hook이 stdout에
`{"decision":"block","reason":"<텍스트>"}`를 내면 Claude는 **같은 턴 안에서**
reason을 피드백으로 받아 계속한다(공식 문서 검증). due인 round의 요약과 대기
중인 main notice들(question 노트, main이 부른 broadcast의 늦게 실패한 send)을 그 reason으로 실어 보낸다. 키스트로크 push는 강등되지 않는다 — main이 먼저 idle이
된 흔한 경우는 여전히 push가 전달하며, hook-reply는 "round가 main 턴 도중
완료"된 경우를 턴 경계에서 닫는 보완이다. A2A Task 보고는 싣지 않는다(§13.7). reason 줄이 hook
클라이언트의 한도(`MAX_REPLY_LINE_BYTES`, 256 KiB)를 넘으면 hook이 버리므로 처음부터 키스트로크로
보낸다(`signal::deliver_fits`).

**능력 협상 = env, 스크립트 불변**: `~/.claude/hooks/caucus-turn-signal` 본문은
바뀌지 않는다. caucus가 **claude main 패널에만** `CAUCUS_HOOK_REPLY=1`을
주입하고(`agent::spawn::build_command`), 그 env 아래의 `caucus signal post`만
`wants_reply: true`를 와이어에 실어 보낸다. `wants_reply`는 false면 직렬화되지
않으므로 sub 패널·codex·구버전 바이너리의 와이어 라인은 바이트 동일하다. 구/신
어떤 조합도 오늘의 fire-and-forget으로 자연 강등된다.

**와이어**: 요청은 §7.4의 turn signal + `"wants_reply":true`. 응답은 같은
연결에 1줄 JSON — `{"action":"allow"}` 또는
`{"action":"deliver","reason":"<round 요약>"}`. 서버(`signal::server`)가 응답
라인의 유일한 writer다(I-6의 따름 규칙).

**런타임 채널**: 서버는 `wants_reply` turn signal을
`(SignalEvent, Some(oneshot::Sender<StopDirective>))`로 전달한다.
`StopDirective`에는 `Deliver{reason}` 변형 하나뿐이다 — **sender drop이 곧
allow**라서, 전달하지 않는 모든 경로(메인 패널 아님, due round 없음, 사람이
compose 중, 런타임 종료)가 코드 0줄로 allow에 정합한다. allow를 "보내는 것을
잊을" 수 있는 경로가 구조적으로 없다.

**전달 판정** (`Multiplexer::handle_signal_with_reply`, 순서대로):

1. reply slot이 있고 수신자가 살아 있다 (`!sender.is_closed()` — 이미 타임아웃한
   hook이 배달을 소비하면 그 결과는 어디에도 전달되지 않는다; 닫혔으면 평범한
   stop으로 처리하고 배달은 키스트로크 push로 남는다).
2. 신호의 패널이 main 패널이다.
3. compose hold가 없다 (`compose_quiet(main)` — "사람이 작성 중이면 자동 전달
   없음" 규칙은 경로 불문이다; hold면 allow, 배달은 grace 해소 후 push가 전달).
4. 배달할 것이 있다: 준비된 워커 (`take_ready_round_deliveries` —
   `collect_workers` pull을 hook reply로 일반화한 것: latch 갱신(I-9) → push와
   동일한 `watch_ready` 판정 → 준비된 워커마다 `render_watch_delivery` 후 그
   watch 제거(I-10))
   **또는** 대기 중인 main notice (`take_main_notice_texts` — §7.5 큐에서
   main에게 가는 것 전체를 batch; push는 push마다 main 턴을 하나 여니까 tick당 1건이지만, reply는
   하나의 이어지는 턴이라 나눠 보내면 notice가 main 턴 하나를 통째로 더
   기다린다). reason은 워커 요약이 앞(primary deliverable), notice들이 뒤.

전달되면 main 턴은 계속되므로 Idle 전이를 생략하고 캡처 턴을 다시 연다
(`reopen_turn_after_hook_delivery` — `note_prompt_delivered`의 형제:
`begin_turn` + `Working` 유지 + `PromptDelivered` 기록. `compose_since`는
**지우지 않는다** — 제출된 입력 라인이 없었으므로).

**타임아웃 사다리**: 런타임 정상 응답 1 이벤트루프 틱(4–20ms) ≪ 서버 oneshot
대기 1500ms (`server::HOOK_REPLY_WAIT`) < 클라이언트 read 2500ms
(`post::HOOK_REPLY_READ_TIMEOUT`) ≪ Claude hook 타임아웃(기본 600s). 서버가
먼저 명시적 allow를 보내는 것이 정상 fail-open 경로이고, 클라이언트 타임아웃은
caucus가 진짜 죽었을 때만 발화한다.

**클라이언트 fail-open 매트릭스** (`post::read_deliver_reason`): deliver 응답이
잘 파싱된 경우에만 block JSON을 출력한다. 그 외 전부 — allow, read 타임아웃,
EOF, 크기 초과, 파싱 실패, 미지의 action — 아무것도 출력하지 않고 exit 0: 턴은
오늘과 동일하게 끝난다. hook이 main의 턴을 실패시키거나 붙잡아 둘 수 있는
경로는 없다.

**수신자 소실 경합**: liveness 확인과 send 사이에 클라이언트가 타임아웃하면
그 워커의 watch는 이미 소진된 상태다. 이때 요약은 즉시 키스트로크로
전달되고(방금 Idle로 전이한 main — push가 착지하는 바로 그 상태), 그것도 실패하면
`dropped-rounds.log`에 남는다. 전체 리포트는 어느 경우든 이미 디스크에 있다
(`rounds/<panel-id>-<n>.md`).

**종결 논증**: block 1회 = 준비된 워커 전체 + main에게 가는 notice 전체
소비이므로, 연속 block은 그 사이 새로 도착한 deliverable(새로 정착한 워커 또는
새 notice)이 있어야만 가능하다 — 종결은
구조적이고 `stop_hook_active` 파싱이 필요 없다. Claude의 연속 block 8회 하드
캡은 추가 안전망으로만 존재한다.

### 7.7 OSC in-band 알림 캡처 — 훅 없는 도구의 신호

**문제**: caucus의 완료 신호는 백엔드의 turn-completion hook 하나다(§7). 훅이
설치되지 않은 세션, 훅/notify 개념이 없는 백엔드(bare shell, 임의 TUI 도구)는
화면 regex 말고는 아무 신호도 못 낸다. cmux의 계층(훅 > OSC in-band > 화면)에서
가운데 층이 비어 있었다.

**해결 (D-1, 캡처 전용 — 정책 없음)**: 터미널 데스크톱 알림 이스케이프 3종을
grid가 파싱해 큐에 담는다:

- **OSC 9** — `9;텍스트` (iTerm2/ConEmu)
- **OSC 99** — `99;메타데이터;본문` (kitty; `k=v` 메타데이터는 해석하지 않고 본문만)
- **OSC 777** — `777;notify;제목;본문` (urxvt/VTE; `notify` 서브커맨드만,
  `제목: 본문`으로 합쳐 저장)

`;`를 포함할 수 있는 필드는 title/hyperlink와 같은 규칙으로 rejoin한다
(`osc_join`). 큐는 패널당 16개 bounded, drop-oldest — 런타임이 매 틱 드레인하므로
캡은 한 틱 안에 폭주하는 프로세스에만 닿고, 그때 살아남는 것은 최신 요청들이다.
title/hyperlink와 달리 이 큐는 **화면 상태가 아니라 이벤트 기록**이다: 터미널
리셋(RIS)이 지우지 않는다 — 알림은 이미 일어난 일이다.

런타임은 매 틱, 큐를 채우는 PTY pump 뒤에 드레인해 패널 manifest 타임라인에
`NotificationSeen` lane event로 기록하고(`manifest::record_notification`, I-2)
최신 텍스트를 `last_notification`으로 유지한다 — `list_panels`가 노출하므로 main
worker는 화면을 긁지 않고도 "이 패널이 방금 주의를 요청했다"를 본다.

**경계 — 캡처는 settle이 아니다**: `NotificationSeen`은 상태 전이를 일으키지
않는다. 훅 없는 패널에 한해 이것을 settle 힌트로 쓸지가 D-2였고, **구현하지
않기로 결정**했다(2026-07): caucus가 스폰하는 모든 프로덕션 패널은 claude(Stop
hook) 또는 codex(notify)라 대상 집합이 비어 있고, 아무도 밟지 않는 settle 경로는
방출자 없는 lane event와 같은 부류의 죽은 분기다. 훅 없는 백엔드가 추가되면
그때 결정하되, 제약은 지금 확정된 그대로다: settle로 쓴다면 반드시 기존
turn-completion 단일 owner(`handle_signal` → `record_turn_completed`)를
경유해야 하며 제2의 settle 경로는 만들지 않는다.

### 7.7b Background work — "끝난 것"과 "깨워지길 기다리는 것"

Stop hook이 발화했다고 해서 에이전트의 작업이 끝난 것은 아니다. Claude Code는
`Stop` payload에 `background_tasks` 배열을 실어 이것을 명시한다 — 자기 설명으로
*"lets hooks distinguish 'session is done' from 'session is paused waiting for
background work to wake it'"*. 배열은 이미 **in-flight만** 담도록 필터링되어
있다: status가 `running` 또는 `pending`이고 backgrounded인 작업만 들어간다.
따라서 비어있지 않다 ⟺ 세션은 깨워지길 기다리는 중이다.

caucus의 watch settle 게이트는 **패널 상태**다(§9 `poll_worker_watch`:
`Working`/`Spawning`이 아니면 latch). 그러므로 이런 Stop을 그대로 통과시키면
아직 일하는 worker의 기여가 latch되고 그 "done"이 main에 배달된다. 규칙:

> **MUST NOT**: `background_tasks`가 비어있지 않은 turn signal은 턴 경계가
> 아니다. `Multiplexer::handle_signal_with_reply`(turn-completion 단일 owner)가
> 이를 mid-turn note처럼 취급한다 — 상태 전이 없음, 매니페스트 기록 없음, reply
> sender는 drop(=allow)되어 에이전트는 그대로 진행한다.

백그라운드 작업이 세션을 깨우면 진짜 Stop이 나중에 도착한다. 그 사이 화면이
멈춘 패널은 watch의 정체 경보(`stall`)가 main에 알린다.

필드가 **없는** 경우(그 필드 이전의 Claude Code, 또는 대응물이 없는 codex
notify)는 "in-flight 없음"이 아니라 "알 수 없음"이며, 종전과 동일하게 턴을
닫는다.

### 7.8 Unbound 신호 — env 없는 hook의 패널 해석

**문제**: §7.1의 패널 신원은 전부 프로세스 env 상속(`CAUCUS_*`)에 실려 있는데,
Claude Code는 살아 있는 대화를 패널의 PTY에서 아무것도 상속받지 않은
프로세스로 옮길 수 있다. 실측 사례: `claude daemon`이 auto-update/복구 시
세션을 `--fork-session`으로 re-host한다 — 새 프로세스는 init 소속이고 env가
없으며, fork라서 **새 conversation id**까지 발급된다. 이후 그 패널의 모든 Stop
hook은 스크립트 첫 줄(`CAUCUS_SOCK` 없음 → exit 0)에서 조용히 죽는다: 패널은
`Working`으로 영구 고착, main이면 hook-reply 경로도 함께 죽어 settle된 round가
영원히 배달되지 않고, `session.json`의 `claude_session_id`도 낡아 `caucus
resume`이 fork 이전 대화를 되살린다. env 상속을 끊는 **모든** 경로가 같은
결함군이다 — daemon re-host는 그중 관측된 하나일 뿐이다.

**구조적 해결**: 신원을 프로세스 상속이 아니라 **hook payload 자체**에서
복원한다. payload에는 Claude가 스스로 아는 것 — `session_id`(conversation id),
`transcript_path` — 이 이미 들어 있다.

- **클라이언트** (`caucus signal post --discover`, §7.3 스크립트의 fallback):
  payload만으로 `UnboundSignal`(wire 마커 `unbound: true`, untagged
  `SignalEvent`가 shape로 판별)을 만들어 temp dir의 모든 `caucus-*.sock`
  (`-ctl.sock` 제외)과 이 머신의 호스트 daemon 신호 소켓
  (`~/.caucus/host/<hostname>/signal.sock`, 32바이트를 넘는 hostname은
  앞부분과 해시로 줄임)에 브로드캐스트하고, 소켓당 응답
  한 줄을 읽는다. 소켓 파일이 곧 레지스트리다 — 별도 상태 파일 없음, 죽은
  소켓은 connect 실패로 자체 스킵. 첫 deliver reason이 이긴다(한 대화의 owner는 최대 하나).
  싣는 것(`UnboundKind`)은 턴 종류(Stop 등)와 프롬프트 제출(`prompt_submit`, 프롬프트
  텍스트 없이 marker만)이다. `PostCompact`·`SessionStart`는 싣지 않는다. 제출은
  모든 소켓에 동시에(소켓마다 스레드 하나) 쓰고 쓰기 쪽을 닫은 뒤 서버마다의 답을
  기다린다. 서버는 그 caucus가 신호를 받아 처리한 뒤에 답하므로, 보통은 소유자가 그
  제출을 같은 claude의 다음 Stop보다 먼저 받는다. 전체는 `SUBMIT_POST_LIMIT`(200ms)를
  넘지 않는다(`post_unbound`) — 그 hook은 이 머신의 모든 Claude Code 세션에서
  발화하므로, 멈춘 서버나 그 종류를 모르는 옛 서버가 있어도 한 세션이 치르는 것은
  많아야 200ms이고, 그 서버가 다른 서버로의 전달을 막지 않는다.
- **서버**: unbound 라인은 항상 reply slot을 받는다(§7.6과 동일한 대기).
  런타임의 `Multiplexer::handle_unbound_signal`이 단일 owner로서 unbound→bound
  변환을 수행한다. 규칙은 하나다: payload의 conversation id가, 그 신호가 온
  호스트에서 도는 패널의 manifest가 지닌 id와 **정확히 같을 때만** 그 패널 자신의
  claude 신호다(env만 잃은 re-host). 그 Stop은 패널을 settle시키고, 그 제출은 패널
  자신의 제출로 센다(§7.11). 그 밖에는 우리 것이 아니다: reply sender를 drop(→
  allow)하고 아무것도 바꾸지 않는다. transcript 계보 — fork의 새 id나 `/clear`가
  시작한 대화의 transcript가 패널의 대화를 부모로 적은 것 — 는 증거가 아니라 추론이라
  Stop이든 제출이든 세지 않는다: 같은 조상에서 갈라진 대화는 모두 그 조상의 id를
  지니므로, 다른 대화의 Stop이 작업 중인 패널의 round를 일찍 settle시킬 수 있다.
  해석된 신호는 기존 owner(`handle_signal_with_reply`, `handle_prompt_submit`)를
  그대로 지난다 — unbound는 그 앞단의 *신원 해석기*일 뿐이다.

**알려진 한계**: 새 conversation id로 옮겨 간 대화(`--fork-session` re-host,
env 없는 `/clear`)는 어느 패널의 것도 아니다 — 그 패널의 턴은 Stop을 잃은 턴처럼
lost-turn 재조정(`reconcile_lost_turn`, §7.9)이 닫는다. 구버전 caucus 서버는 unbound 라인 파싱에 실패해 조용히
버리고, 클라이언트는 그 소켓의 read timeout(2.5s)을 기다린 뒤 fail-open한다 —
fallback 경로에서만 나는 지연이라 수용한다.

### 7.9 Lifecycle 신호 (PostCompact / SessionStart) — local slash command의 settle

**문제**: `/compact`·`/clear`는 Claude Code **로컬 빌트인**이다 — agent 턴을
돌리지 않으므로 Stop hook이 절대 발화하지 않는다. 그런데 submit 경로
(`send_keys(enter=true)`, 직접 타이핑)는 프롬프트 전달로 간주해 패널을
`Working`으로 열었고, 닫는 producer가 없어 패널이 영원히 `working`에 wedge —
그 패널을 낀 round는 settle하지 못했다.

**해결, 두 겹**:

1. **Hook 기반 close(구조적 fix)** — 같은 스크립트(§7.3)를 `PostCompact`
   (인자 `post-compact`) / `SessionStart`(인자 `session-start`)에도 설치한다.
   `caucus signal post`가 payload의 `trigger`/`source`를 stdin에서 승격해
   lifecycle 신호(`kind: post_compact | session_start`)를 소켓에 쓴다.
   런타임(`Multiplexer::handle_lifecycle`)의 규칙:
   - `PostCompact(trigger=manual)` → `/compact` 명령 phase를 닫는다
     (`Working → Idle`). 수동 `/compact` 뒤에는 agent 턴이 없으므로 이
     완료가 곧 phase의 close다.
   - `PostCompact(trigger=auto)` → **무시**. auto compaction은 Claude Code의
     query loop **안에서**, 아직 돌고 있는 턴의 중간에 일어나며 아무것도
     끝내지 않는다. 여기서 닫으면 진짜 작업 중인 패널을 `Idle`로 떨어뜨려
     round를 조기 settle시킨다 — 패널의 진짜 Stop이 나중에 턴을 닫는다.
   - `SessionStart(source=clear)` → 닫는다 (`/clear`는 compaction이 없으므로
     `PostCompact`가 없다).
   - 그 외 모든 `SessionStart` source(`startup`/`resume`/`compact`/미지) →
     무시. `compact`는 compaction이 함께 방출하지만 그 사건의 owner는
     `PostCompact` 하나다.
   닫힘은 `manifest::record_local_command_completed`(I-2 owner)를 경유해
   `LocalCommandCompleted` lane event를 남기고 `derived_state`를 `Idle`로
   재계산한다 — turn signal이 한 번도 없어도 settle된다.

   `trigger`를 payload에서 **읽는다**는 점이 이 설계의 핵심이다. 이전 설계는
   `PreCompact(manual)` 래치를 걸고 뒤따르는 `SessionStart(compact)`가
   래치되어 있을 때만 닫는 방식으로 manual/auto를 *재구성*했다. 그 래치는
   "수동 compact 진행 중"과 "직전 턴의 잔여물"이라는 두 의미를 한 셀이
   지니게 만들었고, 실제 turn signal·새 프롬프트·패널 kill마다 별도의 무효화
   경로를 요구했다. `PostCompact`는 `trigger`를 그대로 실어주므로 래치와 그
   무효화 경로 전체가 사라진다.

2. **send_keys 분류(방어선)** — `send_keys(enter=true)`의 제출 텍스트 첫
   토큰이 로컬 슬래시 커맨드면 `note_prompt_delivered`를 건너뛴다. 이건
   미관 문제가 아니다: `note_prompt_delivered`는 capture turn을 열고 패널을
   `Working`으로 올리며 **worker watch를 arm한다**. 즉 분류에 실패하면 그 커맨드가 *작업으로 등록*되어, 재조정 뒤 그
   phantom watch가 정착해 **커맨드 자기 화면을 워커의 완료 보고로 main에
   배달**한다(실측: 워커 패널 `/model` → `watches=1` → main에 가짜 리포트).

   커맨드는 **무엇이 닫아주느냐**로 두 종류다
   (`classify_local_slash_command`):
   - `HOOK_CLOSED_LOCAL_COMMANDS`(`/compact`·`/clear`) — 턴을 열지 않는다.
     패널은 두 모드 가운데 하나이고 spawn 뒤 바뀌지 않는다. **Hook 모드**(caucus가
     띄운 claude, §7.11)에서는 그것을 제출한 `\r`부터 lane이 커맨드를 돈다고 표시한다
     (`Lane::command`, 시작 시각과 그 `\r`이 끝난 입력 offset). 끝은 넷 가운데 먼저
     오는 것이다: 그 `\r` 뒤에 발화한 그 claude의 아무 hook(자기 lifecycle hook, 제출,
     Stop — 패널이 도는 머신이 그 `\r`을 쓴 뒤 발화했다고 답한 것, `Event::Hook`의
     `entered`가 그 offset 이상), 쓰인 Esc나 Ctrl-C, `COMMAND_LIMIT`(10분). `\r` 전에
     발화해 늦게 온 hook(앞 턴의 Stop)이나 그 머신이 답하지 못한 hook은 끝내지 않는다. 실패하거나 취소된 `/compact`처럼 자기 hook이 끝내 오지 않아도
     표시는 남지 않는다. **Screen 모드**(codex와 그 밖의 CLI)
     에서는 커맨드를 추적하지 않고, 어떤 hook도 턴을 닫지 않는다. 묘비는 어디에도 없다.
   - `HOOKLESS_LOCAL_COMMANDS`(`/model`·`/status`·`/cost`·`/help`·`/config`
     ·`/agents`·`/mcp`·… ) — 아무 hook도 오지 않는다. 표시를 남기면 끝낼
     hook이 없으니 **표시를 남기지 않는다**.

   목록은 의도적으로 보수적이다. 두 실패 방향이 비대칭이기 때문이다 —
   **빠뜨리면** 3층 재조정이 늦게나마 복구하지만, **잘못 넣으면**(실제로 턴을
   도는 커맨드) 턴도 watch도 안 열려 진짜 작업 결과가 main에 영영 도달하지
   않는다. `/init`·`/review`·`/security-review`·`/pr-comments`와 사용자 정의
   커맨드는 턴을 돌므로 목록에 없다. 확신이 없으면 넣지 않는다.

   직접 타이핑은 바이트 단위로 도착해 제출 라인이 이 지점에 존재하지 않으므로
   분류가 불가능하다 — 그 경로는 1층(hook)과 3층(재조정)이 커버한다.

3. **Lost-turn 재조정(PTY-idle fallback)** — `/compact`·`/clear`만 lifecycle
   hook을 방출한다. `/model`·`/help`·`/status`·`/config`·`/agents`·… 는 로컬
   빌트인이면서 **어떤 hook도** 방출하지 않는다. 이들을 직접 타이핑하면
   (제출 시점 분류 불가) 턴이 열린 채 닫을 producer가 전혀 없어 패널이
   `Working`에 영구 wedge한다 — 워커면 그 watch가 정착 못 하고, **main이면
   `main_deliverable`이 열리지 않아** 정착한 워커가 배달 경로 전체를 잃는다
   (실측 증상: "/model로 바꿨더니 워커가 다 끝나도 종료 신호를 못 받음").
   Stop hook이 유실된 경우도 형태가 같다.

   턴이 실제로 안 돌고 있다는 caucus의 유일한 증거는 PTY다: 작업 중인 agent는
   계속 repaint(Claude Code는 경과초·스피너 상태줄을 ~1초마다 갱신)하지만, idle
   프롬프트에 멈춘 agent는 아무것도 방출하지 않는다. 그래서
   `Multiplexer::poll_lost_turns`는 grid `generation`이
   `LOST_TURN_RECONCILE_QUIESCENCE`(현재 20초) 동안 불변이고 **blocked prompt가
   아닌** `Working` 패널을 lost turn으로 보고 재조정한다. grid가 조금이라도
   바뀌면 창이 리셋되므로 진짜 작업 중인 패널은 절대 재조정되지 않는다(오탐
   방지). blocked prompt(선택지/`[y/N]`)는 정적 grid지만 진짜 attention 상태로
   `poll_round_blocked_panels`의 소관이라 제외한다. 단일 규칙이 hook 없는 로컬
   커맨드 계열과 유실 Stop을, main·워커 가리지 않고 한 번에 닫는다.

   재조정 owner `reconcile_lost_turn`은 **결과를 지어내지 않는다**: phantom
   capture turn을 닫고, 그 턴이 열리기 전에 paste한 send 기록을 버리고
   (`SendBook::lost_turn`), `Working → Idle`로 내린 뒤
   `manifest::record_turn_reconciled`로 `TurnReconciled` lane event를 남긴다.
   `TurnCompleted`가 아니라 별도 이벤트인 이유: caucus는 idle을 *추론*했을 뿐
   턴 완료를 *관측*하지 않았으므로 타임라인이 완료를 주장해선 안 된다. I-2대로
   `derived_state`는 lockstep으로 `Idle`이 된다.

Stop hook이 유일한 `Working → Idle` producer라는 §8.3의 전제는 이제
"turn-completion, local-command completion, **또는 lost-turn 재조정**"으로
읽는다 — 셋 다 단일 owner를 경유한다(`handle_signal` /
`handle_lifecycle → record_local_command_completed` / `reconcile_lost_turn →
record_turn_reconciled`). 재조정은 정적 PTY라는 positive 증거와 넉넉한
quiescence 창으로 게이트되어 있어 제2의 자유 settle 경로가 아니다.

**알려진 한계**:

- 재조정은 hook을 방출하지 않는 로컬 커맨드에 대해 최소 `LOST_TURN_RECONCILE_
  QUIESCENCE`만큼 기다린 뒤에야 발화한다 — 즉시 복구가 아니라 지연 복구다.
- quiescence는 "작업 중 agent는 grid를 계속 바꾼다"는 가정에 기댄다. Claude
  Code는 상태줄 애니메이션으로 이를 만족하지만, 정적 화면으로 오래 작업하는
  다른 CLI가 있다면 창을 넘길 수 있다 — 그때는 진행 중 턴이 조기 재조정될 수
  있으므로 창 값은 보수적으로 크게 잡았다.

- `PostCompact`·`SessionStart`는 §7.8의 unbound 경로를 타지 못한다 — env가
  끊긴 패널에서 `/compact`·`/clear`를 하면 이 절의 close는 발화하지 않고
  2번 방어선(send_keys 분류)만 남는다.
- `PostCompact` hook을 방출하지 않는 구버전 Claude Code에서는 1번 층이 통째로
  발화하지 않는다. `caucus doctor`가 hook 설치 여부는 보지만 Claude Code 버전은
  정보로 알릴 뿐 검증하지 않는다.

### 7.10 신호의 주인 — 다른 claude가 띄운 claude의 신호는 세지 않는다

**문제**: env 경로(§7.3)의 신호는 `CAUCUS_*` env로 패널을 지목한다. 그런데 env는
agent가 띄우는 모든 프로세스에 상속된다 — 패널의 agent가 Bash로 `claude -p`를
돌리면 그 중첩 claude의 hook도 같은 패널 id로 신호를 보낸다. 이전에는 그 신호가
패널의 턴 종료로 처리되어 round가 중첩 실행의 답을 last message로 실은 채 조기
배달됐고(실측), `record_turn_completed`가 패널의 `claude_session_id`를 중첩 대화
id로 덮어썼다. main 패널이면 `CAUCUS_HOOK_REPLY=1`까지 상속돼 round가 중첩
claude의 hook 응답으로 빠져나갈 수 있었다.

**규칙**: hook을 실행한 claude 프로세스가 신호의 주인이다. **그 claude가 다른
claude 안에서 태어났으면 패널의 것이 아니다.** 신호는 그 증거가 있을 때만 버리고,
증거가 없으면 이 규칙 전(main)과 똑같이 다룬다.

- Claude Code는 자기가 띄우는 모든 자식(hook, Bash 도구)의 env에 `CLAUDE_PID`를
  자기 pid로 넣는다(2.1.246·2.1.346 바이너리에서 확인: `CLAUDE_PID:String(process.pid)`).
  그래서 Bash 도구가 띄운 중첩 claude는 패널 claude의 `CLAUDE_PID`를 **자기 env에
  지닌 채 태어나고**, 자기 hook에는 그 값을 자기 pid로 덮어 넘긴다. 실측(Linux,
  2.1.346): 패널 claude의 hook은 `python3 → sh -c → claude(패널)`이고
  `CLAUDE_PID`가 그 pid, Bash 도구로 띄운 `claude -p`(백그라운드 포함)의 hook은
  `python3 → sh -c → claude -p → bash → claude(패널)`이고 `CLAUDE_PID`가 중첩
  claude의 pid다. `/clear` 전후로 패널 claude의 pid는 같다.
- `caucus signal post`(Stop·lifecycle)는 hook을 실행한 claude를 `claude`로 싣는다:
  `pid`는 hook env의 `CLAUDE_PID`, `started_by`는 그 claude가 태어날 때 받은 env
  (Linux `/proc/<pid>/environ`, macOS `sysctl(KERN_PROCARGS2)`)가 말하는 것이다 —
  다른 claude의 `CLAUDE_PID`가 있으면 `claude: <pid>`, 없으면(자기 pid뿐이어도)
  `no_claude`, env를 읽지 못했거나 env가 비었으면 비어 있다 — 빈 env는 증거가
  아니다. hook이 도는 동안 claude는 살아 있으므로
  post 시점에 읽는다. codex notify는 `claude`를 싣지 않는다.
- 패널의 agent는 `CLAUDE_PID` 없이 태어난다 — PTY spawn이 지운다
  (`OUTER_AGENT_VARS`, 로컬과 sub-host daemon 모두 `LocalPty::spawn`). caucus를
  claude 안에서 띄워도 같다.
- **판정은 단일 진입점** `Multiplexer::ingest_signal`(로컬 소켓·sub-host 공통)의
  `signal_owner`, 셋 중 하나다.
  - `Nested`: `started_by`가 다른 claude이거나, manifest가 패널의 agent를 claude가
    아닌 것으로 적는다(codex 패널의 claude는 codex가 띄운 것). drop — reply sender도 drop(allow)되고
    manifest·lane event 스트림·round 어디에도 닿지 않는다.
  - `Panel`: manifest가 claude 패널로 적고 `started_by`가 `no_claude`. 패널의 신호다.
  - `Unproven`: `claude`가 없거나(codex notify, 구버전 claude·caucus) 태생 env를
    읽지 못했거나 비어 있었거나, 패널에 manifest가 없다. 무엇을 하느냐는 패널의
    모드가 정한다(`Multiplexer::turn_claim`, §7.11).
- **claude 패널은 Hook 모드로만 있다.** caucus는 claude를 띄울 때 caucus의 hook이
  설치되어 있기를(`hook::check_installed` — 파일을 읽을 뿐이다) 요구하고, 아니면 그
  이유로 spawn을 곧바로 거부한다. claude를 실행해 판정하지 않는다: 판도 태생 env
  읽기도 미리 보지 않고, 어떤 claude든 띄운다. restart는 옛 패널을 내리기 전에,
  resume은 아무것도 복원하기 전에(`check_resume_claude`) 같은 확인을 하고 실패면
  resume 전체를 거부한다. 서브호스트의 claude는 그 호스트의 daemon이 spawn이 올 때
  같은 확인을 하고(spawn이 claude라고 적는다: link 프로토콜 11), welcome은 claude에
  대해 아무것도 싣지 않는다(프로토콜 13). 거부한 패널은 이유를 출력에 남기고 끝나며
  — 그 호스트의 다른 실행 실패와 같다 — `spawned` 답이 그 이유를 싣는다. 서브호스트
  spawn은 모두 만들어질 때 무엇이었는지(`spawn_role`·restart·resume의 복원,
  `host_spawn::SpawnKind`)와 함께 등록되고, 호스트의 답은 `settle_host_spawn` 하나가
  다룬다. 제어 소켓의 `spawn_role`·`restart_panel`은 그 답을 기다려(링크 요청의 기한
  `HOST_GIT_WAIT`까지) 답한다: 거부되거나 기한까지 답이 없으면 그 spawn을 여기서 실패한
  spawn처럼 되돌린다 — 패널을 내리고, Task를 닫으며(restart는 "could not be
  restarted", 복원은 그 이유와 함께), 그 이유를 도구 오류로 돌려준다. 규칙은 하나다
  (`keep_lane`): 있던 lane을 잇는 spawn(restart·resume의 복원)은 그 lane의 기록을
  지니고(`SpawnKind`), 시작되지 못하면 — 호스트가 거부했거나 답하지 않아 되돌리든
  (`undo_host_spawn`), 호스트에 닿기 전에 곧바로 실패하든(`spawn_panel_inner`) — 그
  기록을 다음 resume을 위해 `hosts.unrestored`로 옮기고 worktree는 지우되 branch는 남긴다. 새 lane(`spawn_role`)은 기록이 없어 아무것도 남기지
  않고, 호스트가 거부했으면 agent가 돈 적이 없으니 만든 worktree를 branch째 지운다.
  restart는 옛 패널을 내리기 전에 그 lane의 기록을 잡아 둔다. 패널을 내리는 것과 그
  기록을 `unrestored`로 옮기는 것은 한 번의 이동이고 세션 기록은 그 뒤 한 번 쓴다:
  기록은 살아 있는 패널과 `unrestored` 중 한 곳에만 있고, 패널을 내리지 못하면 모두
  그대로 두고 다음 tick에 다시 시도한다. claude 패널은 `Panel`로 판정된 신호(턴·제출·lifecycle)만 세고
  나머지는 모두 drop한다.
- **패널의 귀속은 첫 신호가 한 번 정한다.** claude 패널마다 귀속 상태
  (`Attribution`: `Unknown` → `Proven` | `Untracked`)가 있고, 중첩 claude의 것이 아닌
  첫 신호가 정한 뒤로 바뀌지 않는다(`Multiplexer::owner_of`). 패널 자신의 claude는
  뜨면서 `SessionStart`를 보내고 다른 claude는 턴 안에서만 띄울 수 있으므로 그 신호가
  먼저 와서 정한다. 귀속은 claude 프로세스의 것이다. 정해지면 곧바로 세션 기록에
  남고(`PanelRecord::attribution`), 아직 돌고 있는 그 claude를 re-adopt한 Hook 모드
  claude 패널만 그 기록에서 시작한다(`adopt_panel`) — 턴 도중이라 자기
  `SessionStart`가 다시 오지 않으므로, 기록이 없으면 중첩 claude의 신호가 먼저 와서
  정할 수 있다. relaunch(`caucus resume`, restart)는 새 claude — 업데이트된 판일 수
  있다 — 를 띄우므로 `Unknown`에서 시작해 그 claude의 첫 신호가 정한다.
  - `Panel`이면 `Proven`: 그 뒤의 `Unproven` 신호는 패널의 claude가 띄운 claude(태생
    env를 읽을 수 없는 sandbox 안 등)의 것이라 그 신호만 알리지 않고 drop한다.
  - `Unproven`이면 `Untracked`: hook에 `CLAUDE_PID`를 주지 않는 claude(2.1.246 이전)나
    태생 env를 읽지 못하는 환경이다. 그런 패널에서는 패널 자신의 신호와 그것이 띄운
    claude의 신호를 가를 수 없다 — 옛 claude는 자식에게도 `CLAUDE_PID`를 주지 않아 그것이
    띄운 claude가 `no_claude`로 읽힌다 — 그래서 `Panel`로 판정되는 신호든 env 없는
    신호든 그 패널의 신호는 모두 drop하고(`SignalOwner::Untracked`), 대화 id를 옮기거나
    턴을 끝내지 못한다. caucus는 이를 패널의 수명 동안 꼭 한 번 — 그 패널의 타임라인에
    lane event(`HooksUnattributed`)로, main에 notice로 — 그 원인대로 알린다
    (`Unattributable`): `CLAUDE_PID`가 없으면 "claude in panel <id> sends hook signals
    caucus cannot attribute: Claude Code 2.1.246 or later is needed. Its turns are not
    tracked; a round with it ends at its fallback.", 태생 env를 읽지 못했으면 "caucus
    cannot read the environment claude <pid> was started with (platform or
    permissions); its turns are not tracked." — 판을 올리라고 하지 않는다.
  - notice는 그것이 말하는 패널에 보내지 않는다(`PanelNotice::to`). main이
    `Untracked`면 main에 보내는 notice는 없고, 사용자가 볼 상태 줄이 그 자리에 선다:
    TUI 상태 줄이 그동안 내내 "main의 claude가 2.1.246보다 낮아 caucus가 추적하지
    못합니다 — claude를 업데이트하고 caucus를 다시 시작하세요"로 시작한다. 그런 main은
    `Idle`로 보이는 일이 없으므로 main에 갈 것은 기다리지 않고 버린다
    (`Multiplexer::main_reachable`): 끝난 worker의 round는 `dropped-rounds.log`로
    쏟고, 대기 notice·resume notice·task notice는 버리며, main을 tenant로 하는
    task는 거절한다. Screen 모드로 되돌리지 않는다 — 옛 claude는 지원하지 않는다.
- **Screen 모드는 claude가 아닌 CLI(codex)뿐이다.** 턴은 화면이 정하고, Stop은
  메시지만 알린다: 대화를 적지 않은 codex notify만 센다. 그 밖의 신호(lifecycle
  포함)는 버리고, watch는 화면 캡처로 결과를 읽는다.
- **어떻게 띄워도 패널이 멈추지 않는다.** 판정은 패널 쪽 상태를 쓰지 않는다 — PTY
  자식 pid(exec하지 않는 wrapper면 claude가 아니다)도, `SessionStart`에서 배운
  pid(놓치거나 wrapper가 claude를 다시 띄우면 낡는다)도 아니다. 증거는 신호를 낸
  claude 자신의 태생 env뿐이라 wrapper·재시작·caucus 재시작 뒤 adopt 어느 것도
  패널 자신의 신호를 drop으로 바꾸지 못한다. drop되는 것은 `CLAUDE_PID`를 지니고
  태어난 claude와 claude 패널에서 증명되지 않은 신호뿐이고, 패널의 agent가 그렇게
  태어나지 않음은 caucus가 spawn 때 보장한다.
- **대화 id는 패널 자신의 신호를 따른다.** claude 패널은 새 대화면 caucus가 만든
  UUID로 `claude --session-id <uuid>`, 재개면 `--resume <id>`로 뜨고, manifest의
  `claude_session_id`는 첫 신호 전부터 그 id다(`agent::spawn::ClaudeSession`).
  `Panel`로 판정된 `SessionStart`만 대화를 옮긴다(`follow_conversation` →
  `manifest::record_conversation` + session record 재기록): source가 `clear`(새
  대화)나 `resume`(이어 받은 대화)일 때, 또는 manifest에 기록된 대화가 없을 때뿐이다.
  `startup`·`compact`는 기록된 대화를 옮기지 않는다. 패널의 Stop은 payload의 대화
  id를 기록한다(main과 같다). `/clear`는 짝 맞추기도 transcript 읽기도 필요 없다 —
  `SessionStart(clear)`가 도착하는 순간 패널의 것인지 정해진다. 바인딩된
  대화와 `--resume`할 수 있는 대화는 다르다 — 턴이 한 번도 없으면 디스크에 대화가
  없다. 그래서 restart·session record·`caucus resume`은 `resumable_session_id()`
  (그 대화의 턴이 caucus에 도착했거나 resume으로 이어 받은 뒤에만 `Some`)를 쓴다.
- env 없는 신호(§7.8)는 이 규칙을 쓰지 않는다 — 패널의 manifest가 지닌 대화 id와
  정확히 같을 때만 그 패널 자신의 것이다. transcript 계보는 세지 않는다.

**알려진 한계**

- 2.1.246보다 오래된 Claude Code나 태생 env를 읽지 못하는 OS에서도 claude 패널은
  뜨지만, 그 hook 신호는 귀속되지 않아 턴이 추적되지 않고 그것이 든 round는
  fallback에서 끝난다. caucus는 패널마다 한 번 알릴 뿐 막지 않는다. main이면
  caucus가 main에 전할 수 있는 것이 없다.
- `caucus doctor`는 `claude --version`이 말하는 판을 정보 한 줄(`claude-version`)로
  알릴 뿐, 판으로도 읽지 못한 것으로도 실패하지 않는다. 그 실행은
  `child_output::output_within`을 쓴다: 자기 프로세스 그룹에서 돌고 두 파이프를 각자의
  스레드가 읽어, 끝나면 파이프가 닫히기를 잠깐(`CLOSE_GRACE`) 기다린 뒤 그룹을 통째로
  죽이고 그때까지 읽은 것을 쓴다 — 그것이 띄워 출력을 쥔 래퍼의 자식이나 업데이터가
  답을 막지 않고 남지도 않는다. 5초 안에 끝나지 않으면 그룹을 죽이고 그때까지 쓴
  것을 인용한다. doctor의 ssh와 hook 자가 검사도 같은 읽기를 쓴다.
- `CLAUDE_PID`를 지우고 띄운 중첩 claude(`env -u CLAUDE_PID claude -p`, `env -i`)는
  `no_claude`로 읽혀 패널의 신호로 센다. 패널을 멈추게 하지는 않는다.
- 패널의 claude를 띄우기 전에 `CLAUDE_PID`를 스스로 export하는 launcher면 패널
  자신의 신호가 모두 drop된다. caucus가 지운 변수를 launcher가 다시 넣어야만
  생긴다.
- macOS의 태생 env 읽기(`KERN_PROCARGS2`)는 CI에서 보통 프로세스로 검증했고, 실제
  claude로는 실측하지 않았다. 읽지 못하면 claude spawn이 거부된다.
- `caucus signal note`·`caucus task update`는 agent의 셸에서 쓰라고 만든 채널이라
  상속 env를 그대로 신뢰한다(턴을 끝내지 않는다).

### 7.11 제출 신호 (UserPromptSubmit) — 턴은 claude가 센다

**문제**: caucus는 자기가 쓰거나 넘긴 `\r`로 프롬프트 제출을 세 왔다
(I-9). 그런데 `\r`은 제출이 아닐 수 있고(선택 메뉴의 답,
빈 Enter, 줄바꿈 키), 제출이어도 턴 하나와 짝지어지지 않는다. 같은 카운터에서
세 번 연속 리뷰가 Enter 회계의 엣지를 찾았다.

**실측**(claude 2.1.346, hook payload와 transcript 기록):

- `UserPromptSubmit`는 타이핑한 프롬프트, paste+Enter, 턴 도중 큐에 넣은
  프롬프트에 발화한다. 빈 Enter, Ctrl+J·Alt+Enter, 권한 메뉴 답, `/compact`·
  `/clear`·`/status`, `!cmd` 셸 줄에는 발화하지 않는다. 모든 payload에
  `prompt_id`가 있고 그것이 턴의 이름이다. 큐에 넣은 프롬프트의 제출은 넣는
  순간, 돌고 있는 턴의 `prompt_id`로 발화한다.
- 그래서 제출 수 ≠ Stop 수다. 도구 호출 중 큐에 넣은 프롬프트는 돌던 턴에
  흡수된다(Stop 하나). 텍스트만 출력하는 중 넣은 것은 Stop 뒤 새 `prompt_id`의
  턴으로 돈다(제출 없이). 둘을 넣으면 한 턴으로 함께 빠진다. Esc로 끊긴 턴은
  Stop이 없다.
- caucus가 send 끝에 단 marker 줄 `[caucus send <ULID>]`은 제출 신호의 `prompt`에
  그대로 실린다: Enter를 늦춘 paste, 한 Enter로 함께 제출된 paste들(id가 모두 한
  제출에), `<pasted_content>`로 감싼 긴 paste, paste 뒤에 사용자가 친 글, 입력창에
  남아 있던 글 뒤의 paste. 텍스트와 `\r`을 bracketed paste 없이 한 번에 쓰면
  claude는 그 묶음을 paste로 받아 `\r`이 제출하지 않았고, marker는 다음 Enter에
  실려 갔다.
- 턴 도중 흡수된 프롬프트에는 `user` 기록이 없다: 텍스트는 `queued_command`
  attachment(`commandMode` `prompt`)에만 있다(그 밖에는 queue-operation의
  `enqueue`·`remove`와 API 요청 기록). 흡수는 그 뒤 API 호출 한 번 이상 앞서므로
  Stop 때는 이미 디스크에 있다. Stop 뒤 큐에서 꺼낸 프롬프트는 제출 신호 없이 턴을
  열고, 그 `user` 기록(`promptSource` `queued`, 새 `promptId`)은 Stop hook 뒤에
  쓰인다 — 그 턴의 Stop이 그것을 본다.
- background task 알림도 큐에 들어가고, claude가 그것을 돌릴 때 marker 없는 제출
  신호가 온다.
- 턴을 도는 슬래시 커맨드(`/cmd args`) 뒤의 marker 줄은 인자로 남는다: 제출 신호의
  `prompt`, `user` 기록의 `<command-args>`, 펼친 커맨드의 meta `user` 기록에 모두
  있다. 턴 도중 넣은 슬래시 커맨드는 흡수되지 않고 큐에서 꺼내져 제 턴으로 돌며,
  그 제출 신호는 넣을 때가 아니라 돌 때 새 `prompt_id`로 온다.
- claude는 시작할 때 bracketed paste를 켠 뒤 끄지 않는다: 12초 도는 Bash 도구
  동안에도, 선택 메뉴에서도 `?2004l`을 쓰지 않았고 Stop과 메뉴에서 `?2004h`를 다시
  썼다.

**규칙**: 패널의 모드는 spawn 때 정해지고 바뀌지 않는다(`Multiplexer::hook_mode`).
claude 패널은 언제나 Hook 모드다 — caucus가 띄운 claude는 첫 바이트부터 caucus의
hook을 돌린다. 그 신호를 귀속할 수 없는 claude도 띄우되 한 번 알린다(§7.10): caucus는
claude를 띄우기 전에 그 호스트에 hook이 설치됐는지 확인하고(`hook::check_installed` —
스크립트가 실행 가능하고 `# caucus-turn-signal v<N>` 줄의 N이 이 빌드가 받는 최소판
`TURN_SIGNAL_MIN` 이상이며 `settings.json`이 hook 이벤트마다 현재 명령을 돌리는지;
서브호스트는 그 daemon이 spawn이 올 때 확인한다), 없으면 spawn을 거부한다(`caucus init
--install-hook`). 판이 없거나 낮은 스크립트는 이름으로 찾은 다른 판의 caucus를 부르므로
설치되지 않은 것과 같다. 더 높은 판, 곧 다른 빌드가 쓴 스크립트는 받는다 — 같은 머신의
두 빌드가 서로의 스크립트 때문에 spawn을 거부하지 않는다. 확인 자체는 아무것도 쓰지
않는다: `caucus init --install-hook`은 이 빌드의 스크립트를 쓰고, 서브호스트의 bridge는
연결마다 그 스크립트가 이 확인을 통과하지 못할 때만 쓴다(§7.2).
`caucus doctor`도 같은 확인을 `claude-hooks`로 보인다. `caucus resume`은 아무것도 복원하기 전에 이 확인을 한 번
하고(`check_resume_claude`), 실패하면 그 안내와 함께 resume을 거부한다 — 패널을 하나씩
실패시키거나 hook 때문에 Task를 닫지 않는다. 서브호스트의 claude 패널은 resume에서
그 호스트가 연결되면 곧바로 spawn을 보낸다; 호스트가 거부하면(hook이 없으면) Task를 그 이유와 함께 닫으며 그 호스트를 고친 뒤 다시 resume하라고
알리고, 패널은 다음 resume을 위해 세션 기록에 남는다(`hosts.unrestored`). hook을 `--settings`로 넘기지 않으므로 설치된 hook과
겹쳐 한 이벤트가 두 번 오는 일이 없다. codex와 다른 CLI는 Screen 모드다: 어떤
hook(Stop, 제출, lifecycle — codex notify도)도 그 턴이나 로컬 커맨드를 바꾸지 않고,
턴은 `\r`이 열고 화면이 닫는다(`poll_lost_turns` — 거기서는 경고가 아니라 정상
경로다). 대화를 적지 않은 codex notify(§7.10)가 말하는 것 — `last_message`, transcript,
그 턴의 커밋, 맡은 Task의 리마인더 — 은 기록하되 턴을 끝내지 않는다(`manifest::record_turn_report`):
`TurnCompleted` 대신 `TurnReported`를 남기고 `derived_state`를 건드리지 않는다.
`last_message_since`는 둘 중 하나가 표시 뒤에 있어야 메시지를 새것으로 보므로, 화면이
그 턴을 닫으면 watch는 그 메시지를 결과로 읽는다. Hook 모드 패널에서는 패널 자신의 claude로 증명된(§7.10의 `Panel`) 신호만
패널의 것으로 세고, 그 밖의 신호는 버린다. Hook 모드에서:

- **send는 스스로를 밝힌다**: claude가 `user` 기록에 프롬프트로 남길 줄이면,
  그리고 그때만 caucus는 send에 marker를 달고 기록한다. claude 패널(manifest의
  `agent_cli`가 claude)에 Enter로 제출하는 줄 가운데, 화면에 선택 메뉴·대화상자가
  있을 때 쓴 답(claude는 도구 결과에 남긴다), 슬래시 커맨드, `!` 셸 줄을 뺀 모든
  줄이다. 답인지는 그 send를 쓰는 순간의 화면으로 가른다. 슬래시 커맨드는 쉬는
  claude에만 쓴다(아래 입력 lane): 턴 도중이면 claude가 그것을 큐에 넣었다가 Stop 뒤
  새 `prompt_id`로 돌리므로, 쉬는 패널에 써서 그 자신의 제출이 턴을 열게 한다.
  어떤 커맨드가 턴을 도는지 목록은 필요 없다. marker 줄 `[caucus send <id>]`은
  줄 맨 앞에 있을 때만 센다. caucus는 claude 패널에 쓰는 글 속의 marker 여는 말을
  `\[caucus send `로 바꾸므로(`[task`처럼) marker 줄은 caucus가 붙인 것뿐이다.
- **입력 lane**(`session::runtime::lane`): 패널 PTY에 쓰는 모든 입력은 패널마다
  하나인 `Lane`에 사건으로 들어가고, 순수 함수 `lane::step(lane, 사건, 시각, View)`
  하나가 다음 lane, 쓸 바이트, 줄 답을 정한다. `View`는 그 순간 런타임이 본 패널이다.
  규칙(MUST)은 모듈 문서에 있고, 참조 모델과 생성 입력으로 검사한다(`lane/spec.rs`).
  요지: send·`send_key`는 온 순서대로 쓰고, 사용자의 키와 paste, `ctrl_c`,
  `select_option`, 선택 메뉴가 떠 있을 때의 `send_key`는 곧바로 쓴다. 조건 판정·
  marker·답인지·envelope 준비·슬래시 규칙은 모두 바이트를 쓰는 순간의 `View`로 정한다.
  빚진 Enter는 paste와 그 Enter 사이(`submit_delay_for`, 100ms–2초)에만 있고, 그동안
  다음 send는 기다린다 — 두 send가 한 Enter를 나누지 않는다. caucus는 자기 글을
  입력창에 남기지 않는다: 입력줄은 비었거나, 사용자의 것이거나, Enter를 빚진 send의
  paste를 쓴 그대로 지닌다(`Line`은 `Empty`·`User` 둘뿐). 그 줄의 맨 `\r`은 누가
  눌렀든 그 send의 Enter다. 다른 키나 paste(Alt-Enter, Ctrl-J, 화살표, Forward Delete,
  Esc까지 모두)는 줄을 통째로 사용자에게 넘긴다: send는 `Unsubmitted`로 답하고, lane은
  `Note::Dropped`를 내어 그 marker 기록을 지우고 그 paste가 연 턴을 닫고, 그 paste가
  무장한 watch를 거둔다 — 그 watch만, id로(`WatchId`): main이 그 뒤 `queue_tasks`로
  설정한 watch는 새 id를 받아 main의 것이 되므로 남되, 그 시작 표시가 거둔 턴 뒤로
  옮겨져(`watch_past_withdrawn_turn`) 그 턴의 어떤 것도 결과로 읽지 않는다 — 쉬는
  패널에 건 watch처럼 곧 출력 없이 정착한다. 옮기지 않는 것은 시작 표시와 paste 때의
  턴 표시(`PastedTurn::mark`) 사이에 턴이 끝난 watch뿐이다: 그 watch는 paste 전에 끝난
  턴을 기다렸고, 그 턴이 결과다(`turn_ended_between`). Ctrl-C는 줄을
  지우고 send를 `Interrupted`로 답하며 같은 note를 낸다. 선택 메뉴가 떠 있는 동안의
  키는 메뉴에 답하고 줄은 그대로 둔다. Enter 없는 send는 쓴 글을 사용자에게 넘긴다.
  키 가운데 줄을 제출하는 것은 맨 `\r` 하나뿐이다. 사용자가 친 글 위에는 붙인다: send는
  사용자가 그 패널에 마지막으로 친 키 뒤 `COMPOSE_GRACE`(5초) 동안 기다렸다가
  (`View::composing`, 패널마다) 그 위에 붙고, 그 Enter가 함께 제출한다. 기다릴 수 없는
  send(`now_only`)는 그동안 거부한다. claude에는 슬래시 커맨드를 Enter와 함께 보낼 때만
  받는다 — Enter 없는 `/…` send는 거부한다(나중에 따로 보낸 Enter가 제출하면 아무도 그
  커맨드를 추적하지 않는다). 다른 CLI에는 텍스트로 쓴다. 슬래시 커맨드는 쉬는 claude가 로컬 커맨드를 돌리지 않고 선택 메뉴도 없을
  때만 쓰고, 차례가 왔을 때 바쁘면 쥐지 않고 거부한다 — 뒤의 send를 막지 않는다.
  hook이 닫는 로컬 커맨드(`/compact`·`/clear`)는 hook 모드 패널에서만, 그것을
  제출한 Enter부터 그 Enter 뒤에 발화한 그 claude의 hook, 쓰인 Esc·Ctrl-C,
  `COMMAND_LIMIT`(10분) 가운데 먼저 오는 것까지 돈다. hook 없는 것은 그 선택 화면이 떠 있는 동안 돈다. 기다리는 것은 셋뿐이다: 시작하지 않은 agent(
  `Spawning`, 또는 bracketed paste가 꺼진 claude에 Enter로 제출하는 줄)에 보낸 send는
  받아들인 때부터 `START_LIMIT`(10분)이 지나면 쓰지 않고 답하고, 사용자가 치는 패널에
  보낸 send는 그 grace가 지나기를 기다리고, 빚진 Enter는 아래 조건부 send 규칙대로
  쥔다. 답은 그것을 참으로 만드는 쓰기와 함께 준다: `send_keys`·
  `send_key`의 답은 그때까지 기다린다. `broadcast`는 기다리지 않는다: 받아들인 순간
  패널마다 send가 어디 있는지로 곧바로 답한다 — `written`(글이 쓰였다), `queued`(아직
  아무것도 쓰이지 않았다), `refused`·`failed`(이유와 함께, 아무것도 쓰이지 않았다).
  쓰이지 않은 것을 `ok`로 알리지 않는다. 그 뒤 실패한 send(시간 안에 쓰이지 않음, 제출되지
  않음)는 broadcast를 부른 패널에 `[caucus]` notice로 알린다(`PanelNotice::Undelivered`).
  부른 패널은 호출 줄의 `caller`다: `mcp-serve --caller <panel>`이 자기 호출마다 찍는다.
  caller가 없으면(사용자의 `caucus ctl`) 로그에 남기고, main에 기본으로 보내지 않는다.
- **사용자 paste는 paste mode가 꺼져 있으면 키다**: 에이전트가 bracketed paste를 켜지
  않은 패널에 사용자가 붙여 넣은 글은 `\r`마다 끊어 키로 쓴다 — `\r` 하나는 그 앞 줄의
  제출, 나머지는 편집. 키 하나의 `\r` 규칙(`lane::submits`)과 같은 판정이다.
- **marker는 쓴 그대로의 줄에만 있다**: `\r`이 제출했다고 이름 대는 marker
  (`Note::Submit`의 `sends`)는 자기 send의 것, 또는 그 Enter가 맡은 paste의 것뿐이다.
  빚진 paste의 줄은 손대지 않은 그대로이므로 늘 그 marker를 지닌다. 사용자의 줄
  (`Line::User`)은 marker를 지니지 않는다: 사용자가 가져간 paste의 기록은 지워졌으니,
  그 marker를 실은 제출 신호는 사용자의 Work 턴을 연다.
- **제출 신호는 marker id만 싣는다**: hook은 `prompt`를 지우고 그 안의 id만 보낸다.
  id가 하는 일은 둘이다. 빚진 Enter의 paste가 그 제출에 있으면 맨 `\r`이 그것을
  제출한 것이라 그 Enter를 정산한다(send에 `ok`, 쓰지 않음). 없으면 Enter는 빚진 채 남는다: 그 paste는 아직 입력창에 있다.
  그리고 제출이 여는 턴의 종류를 정한다: caucus가 아는 send의 종류(작업 프롬프트가
  task envelope을 이긴다), 아는 것이 없으면 사용자의 턴이다. 제출은 send를 소비하지
  않는다 — claude는 큐에 넣는 프롬프트도 넣는 순간 제출하므로, 받아 돌렸다는 것은
  Stop의 transcript만 말한다.
- **send 기록**(`SendBook`): 기록은 claude 패널에 paste할 때 생기고, 상태는
  둘이다. `Pasted`는 Enter를 아직 쓰지 않은 것,
  `Entered`는 그 줄의 `\r`이 제출했거나 제출 신호가 그 marker를 실은 것이다.
  Stop에서 패널을 `Working`에 두는 것은 `Entered` 기록뿐이다. 기록을 지우는 길은
  넷뿐이다: 그것을 받았다고 보고한 Stop, 대화가 바뀐 것(`/clear`, `/resume`, 새
  transcript — SessionStart가 다른 대화를 알리면 패널의 기록을 모두 버린다),
  사용자가 Enter 전에 그 줄을 가져간 것(`Note::Dropped`), 그리고 lost-turn
  reconcile. reconcile은 잃은 턴이 열리기 전에 paste한 기록만 버린다: 기록마다
  paste할 때 패널이 연 capture turn 수를 적어 두고, 잃은 턴의 번호 이하인 것을
  버린다. 그 턴이 도는 동안 paste한 send는 남아 제 턴을 기다린다. 패널이 없어지면
  그 기록도 함께 없어진다.
- **턴을 여는 것**: caucus send의 paste(지금처럼 — watch와 조건부 send가 "send가
  곧 `Working`"을 전제한다), 또는 caucus가 보지 못한 프롬프트의 제출 신호. send의
  턴이 Enter 전에 Stop으로 닫혔으면 그 제출이 같은 종류로 다시 연다. paste가 연 턴은
  사용자가 그 줄을 가져가면 그 자리에서 닫힌다(`withdraw_pasted_turn`,
  `TurnReconciled`) — 패널이 그 paste로 `Working`이 됐고 그 뒤 다른 턴이 열리지 않았을
  때만. 이미 돌던 턴은 그대로 둔다.
- **턴을 닫는 것**: Stop. Stop hook은 transcript 전체에서 claude가 받은 send의 id를
  읽어(`sends_taken`) 싣고 — 프롬프트 텍스트를 담은 `user` 기록(도구 결과는 빼고)과
  `queued_command` attachment에서만, 큐에 들어가 있을 뿐인 `enqueue`는 빼고 —
  caucus는 그 send를 기록에서 지운다. 보고되지 않은 send가 남았으면 claude가 아직
  돌리지 않은 것이라 `Working`을 유지하고 capture turn을 다시 연다. 돌지 않을
  send는 lost-turn probe가 패널을 닫으며 버린다(위의 reconcile 규칙). 사용자가 턴 뒤에 큐에 넣은
  프롬프트는 추적하지 않는다: 그 패널은 Stop에서 `Idle`이 되고, 큐에서 꺼낸 턴은
  보이지 않는다. 다른 id의 제출은 그 턴이 Stop 없이 끊겼다는 뜻이라 capture turn을
  닫고 새로 연다 — caucus는 패널마다 마지막 `prompt_id`만 둔다.
- **`\r`은 아무것도 세지 않는다**: hook 패널에서 lane의 `Note::Submit`은 세지도
  턴을 열지도 않는다(`apply_write`). 빚진 Enter가 있는 동안 쓰인 다른 맨 `\r`(사용자의
  Enter, `send_key`)은 그 paste의 Enter이므로 lane이 그 Enter를 정산하고, 그
  paste의 marker를 실은 제출도 정산한다.
- 로컬 커맨드의 lifecycle close는 턴도 상태도 건드리지 않는다 — claude가 그
  커맨드에 턴을 열지 않았다. hook-reply 배달이 이은 턴은 다음 Stop이 닫는다.

**모드는 고르지 않는다**: spawn 때 정해진 모드 그대로다(위 규칙). env 없는
Stop(§7.8)이 Hook 모드 패널로 해석되면 그 Stop도 transcript에서 읽은
`sends_taken`을 싣고 env를 지닌 Stop처럼 처리되고, env 없는 제출도 같은 대화 id로
해석되면 패널 자신의 제출로 센다.

**알려진 한계**

- codex는 Screen 모드다: 턴은 화면이 닫고, notify는 `last_message`와 커밋,
  리마인더만 남긴다. codex 0.175에는 `UserPromptSubmit`/`Stop` hook이 있지만
  `codex exec`에서 `-c hooks.*`로는 발화하지 않아 검증하지 못했다.
- caucus의 hook이 설치되지 않은 호스트에서는 claude를 띄우지 않는다.
- 손으로 친 `!cmd` 셸 줄은 제출 신호가 없어 hook 패널에서 `Working`으로 잡히지
  않는다. caucus send의 `!` 줄은 paste가 턴을 연다.
- background task 알림이 연 턴은 marker가 없어 사용자의 턴으로 열린다.
- caucus send를 큐에서 입력창으로 되돌리면(`popAll`) 그 send는 보고되지 않아
  패널이 `Working`에 남는다. 다시 제출되어 돈 턴의 Stop이나 lost-turn reconcile이
  닫는다. caucus send의 제출을 사용자의 다른 `UserPromptSubmit` hook이 막은 때도
  같다.
- Enter 없이 쓴 텍스트에는 marker가 없다. 뒤에 따로 쓴 Enter가 그것을 제출하면
  사용자의 턴으로 열린다.
- 답인지는 화면 판독으로 가른다: 판독이 알아보지 못한 대화상자에 쓴 답은 marker가
  붙고, 그 기록은 lost-turn reconcile이 버릴 때까지 패널을 `Working`에 둔다.
- 대화가 바뀐 것은 SessionStart hook으로만 안다.
- 빈 Enter도 send라 빚진 Enter 뒤에 쓰인다: 앞 send의 Enter가 줄을 이미 제출했으면
  빈 줄을 제출하고 아무것도 세지 않는다.
- hook이 닫는 로컬 커맨드가 실패해 그 hook이 오지 않으면, 화면이 쉬는 프롬프트로
  돌아왔다고 판독될 때까지(최소 5초) 그 패널의 슬래시 커맨드는 거부된다.
- marker 줄은 패널 화면과 transcript에 그대로 보인다.
- Stop hook은 Stop마다 transcript 전체를 읽는다.
- marker id를 싣지 않는 구버전 hook 바이너리(sub-host의 사본 등)와 짝지어지면
  send가 보고되지 않아 매 턴을 lost-turn reconcile이 닫는다.
- `list_panels`의 상태는 manifest의 lane event에서 나오고 Stop마다
  `TurnCompleted`가 기록되므로, 큐에 있던 프롬프트의 턴 동안에도 `idle`로 보인다.
  watch가 보는 패널 상태는 `Working`이다. 카운터 경로도 같다.

---

## 8. Manifest & LaneEvent

### 8.1 AgentManifest 스키마

```json
{
  "agent_id": "01HXY...",
  "session_id": "01HXX...",
  "role": "reviewer",
  "agent_name": "reviewer-r1",
  "panel_id": "01HXY...",
  "agent_cli": "claude",
  "worktree_path": null,
  "model": "opus",
  "label": null,
  "status": "live",
  "created_at": "2026-05-16T14:20:00Z",
  "started_at": "2026-05-16T14:20:02Z",
  "exited_at": null,
  "lane_events": [
    { "kind": "started", "ts": "2026-05-16T14:20:02Z" }
  ],
  "current_blocker": null,
  "derived_state": "idle",
  "error": null
}
```

`tmux_pane_id` → `panel_id`로 교체, `agent_cli` 필드 추가(claude/codex).

### 8.2 LaneEvent 종류 (claw-code 차용 + caucus 확장)

```rust
enum LaneEventKind {
    Started,           // AgentManifest::new
    PromptDelivered,   // Multiplexer::note_prompt_delivered (유일한 Idle→Working 경로)
    TurnCompleted,     // manifest::record_turn_completed — turn signal 수신 (kind 무관)
    Blocked { blocker: LaneEventBlocker },   // 같은 함수, tool_blocked 신호
    Failed  { blocker: LaneEventBlocker },   // 같은 함수, error 신호
    CommitCreated { provenance: LaneCommitProvenance },
                       // Multiplexer::record_commit_provenance — last_message가 지목하고
                       // git이 (a) 실재하는 커밋이고 (b) 이 패널의 브랜치 위에 있다고
                       // 확인해 준 SHA만
    CommitSuperseded { commit: String, by: SupersededBy },
                       // Multiplexer::record_commit_supersessions — 브랜치가 더는
                       // 갖고 있지 않은, 앞서 기록된 커밋
    NoteRecorded { note_kind: NoteKind, body: String },
                       // manifest::record_note — mid-turn `caucus signal note`
                       // (§7.5). 상태 전이 없음: 턴은 계속된다
    NotificationSeen { body: String },
                       // manifest::record_notification — 패널 프로세스가 in-band로
                       // 방출한 OSC 9/99/777 데스크톱 알림 (§7.7). 캡처 전용:
                       // 상태 전이 없음, settle 의미론 없음
    WorktreeCreated { path: PathBuf },       // Multiplexer::spawn_panel_inner
    WorktreeRemoved { path: PathBuf },       // worktree::cleanup::record_removals
    TaskReminded { task: String, upto: Option<usize> },
                       // Multiplexer::remind_unreported_tasks — 맡은 A2A Task를
                       // 보고 없이 둔 채 턴을 끝내 리마인더를 보냄 (§13.7).
                       // Task 상태 전이 아님. upto는 그 리마인더가 다루는 지시의
                       // 수(0.14.2 전 caucus가 남긴 것에는 없음)
}
```

`SentinelReceived` → `TurnCompleted`로 교체, `ResponseFileWritten`은 제거(라이브엔
응답 파일이 없다).

**모든 변형에 프로덕션 생산자가 있어야 한다.** 위 주석이 그 생산자이며,
`every_lane_event_kind_is_written_by_a_production_site` 테스트가 고정한다 —
변형을 추가하면 exhaustive match가 컴파일을 막고, 생산자를 지우면(테스트 코드에만
남으면) 실패한다. 방출하지 않는 이벤트를 열거하는 타임라인은 없느니만 못하다:
읽는 쪽이 영영 오지 않을 기록을 기다린다. §8.3의 `DerivedState`와 같은 규칙이다.

`Finished`는 없다. caucus의 유일한 완료 신호는 백엔드의 turn-completion hook이라
"위임받은 작업을 끝냈다"와 "턴이 끝났다"는 한 번 도착하는 같은 사건이다 — 그래서
caucus는 둘을 구별하는 척하는 대신 sub-agent 시스템 프롬프트에 계약으로 못박는다
(`SUBAGENT_TURN_CONTRACT`: 턴을 끝내는 것은 일이 끝났다는 주장이다, §4).

**provenance는 조인이지 언급이 아니다.** worktree는 메인 체크아웃 및 다른 모든 패널의
worktree와 **object DB를 공유**한다. 그래서 `git rev-parse`만으로는 "실재하는 커밋"밖에
증명되지 않는다 — 형제 패널이 만든 커밋도, `git log`에서 읽은 남의 커밋도 내 worktree에서
그대로 resolve된다. `extract_branch_commit`은 두 번째 조건을 함께 요구한다: 그 커밋이
**이 패널의 브랜치에서 도달 가능**할 것. 이게 빠지면 에이전트가 남의 커밋을 *언급*하기만
해도 자기 작업으로 기록되고, 그 커밋은 이 브랜치에 있던 적이 없으므로 다음 턴에
`CommitSuperseded{Unknown}`까지 찍힌다 — 검증하지 않은 조인 하나가 거짓 기록 둘을 낳는다.
이것이 아래 supersession이 서 있는 전제이기도 하다: 기록된 커밋은 기록되는 시점에 그
브랜치 위에 있었다. 그래야 나중의 "브랜치에 없다"가 애초에 없던 커밋이 아니라 진짜
사라짐이 된다.

SHA 후보는 메시지의 hex run **전부**를 본다. 십진수도 hex digit이라 "processed 1048576
bytes, committed abc1234de" 같은 문장에서 첫 run은 커밋이 아니고, 첫 후보에서 멈추면
뒤에 있는 진짜 SHA를 통째로 놓친다.

**커밋 계보는 저장하지 않고 타임라인에서 파생한다.** 에이전트가 amend/rebase하면
지난 턴에 announce한 SHA는 어느 브랜치도 갖지 않는 커밋을 가리킨다 — 그대로 두면
타임라인이 `git log`가 보여줄 수 없는 커밋을 계속 주장한다. 타임라인은 append-only라
그 사실을 `CommitCreated`에 되쓸 수 없으므로, 나중 사실은 나중 이벤트다:
`record_commit_supersessions`가 매 turn signal에 `live_commits()`를 브랜치에 대고
확인해(`provenance::detect_supersession`) 사라진 커밋마다 `CommitSuperseded`를
append한다. 판정은 git이 한다:

- `merge-base --is-ancestor`가 "아니오"(exit 1)라고 해야만 사라진 것으로 본다.
  git이 답을 못 하면(브랜치 없음/repo 없음, exit 128) 주장하지 않는다 — "모른다"를
  "없어졌다"로 적는 것이 타임라인에 거짓을 남기는 유일한 방향이다.
- 무엇이 대체했는지는 `git patch-id --stable`로 찾는다. amend/rebase는 sha만 바꾸고
  patch는 보존하므로 같은 patch-id를 가진 커밋을 이름으로 댈 수 있다
  (`SupersededBy::Commit`). 내용까지 바꾼 amend나 drop된 커밋은 대응하는 patch가
  없어 `SupersededBy::Unknown` — 사라졌다는 사실만 적고 추측하지 않는다.

커밋의 3-상태(살아있음 / 지목된 커밋으로 대체됨 / 대체됐으나 미상)는 이 두 이벤트에서
**읽어서** 얻는다(`AgentManifest::live_commits`). 그래서 `LaneCommitProvenance`에는
`superseded_by`도 `lineage`도 없다 — 계보는 `CommitSuperseded` 체인 자체이고, 같은
사실을 두 곳에 적으면 둘이 어긋날 자유가 생긴다.

`canonical_commit`도 없다. caucus는 통합을 하지 않는다 — `worktree add/remove`만 돌고
`merge`/`rebase`/`cherry-pick`은 한 번도 실행하지 않는다. lane 브랜치가 통합 브랜치에서
어떤 커밋이 되는지는 세션 밖에서 사람이 정하고, squash될 수도, caucus가 끝난 뒤일 수도
있다. 관측할 수 있는 순간이 없는 필드는 영원히 `None`이므로 `Finished`와 같은 이유로
두지 않는다. caucus가 통합 단계를 소유하게 되면 그때 그 머지를 수행한 주체가 쓰는
`CommitIntegrated` 이벤트로 돌아온다.

`WorktreeRemoved`만 multiplexer가 쓸 수 없다. cleanup job이 도는 시점엔 패널이 이미
detach돼 manifest가 live 맵에서 사라졌고, 제거는 거부될 수도 있다(I-8: 살릴 수 없는
작업이 든 worktree는 디스크에 남긴다). 그래서 cleanup 워커가 `CleanupJob.owners`
(`WorktreeOwner`)를 받아 **실제로 지운 것**(`summary.removed_worktrees`)만 디스크의
manifest에 append한다 — 의도가 아니라 결과를 적는다. 그 시점에 워커가 그 manifest의
유일한 소유자라 경합이 없다.

**발행.** persist된 lane event는 프로세스 broadcast(`agent::lane_bus`)로 나가고
`subscribe_lane_events`(§10.3)가 그것을 흘린다. 유일한 publisher는 `manifest::to_disk`다:
쓰기가 성공한 뒤 아직 발행하지 않은 event를 순서대로 내보내므로, stream은 어느 mutator가
append했든(cleanup 워커 포함) 디스크의 timeline과 같고, 쓰기가 실패한 event는 다음 성공한
쓰기 때 나간다. `manifest::read`로 읽은 기존 timeline은 다시 발행하지 않는다.

### 8.3 derived_state

```
working                     (PromptDelivered 후, 다음 turn signal 전)
idle                        (turn signal 수신 — 다음 지시 대기. 프롬프트를 받은
                             적 없는 새 manifest도 idle로 태어난다)
awaiting_selection          (grid에 화살표-탐색 선택 메뉴 — turn signal 없이 중단, §8.3)
blocked_permission_prompt   (turn이 tool_blocked로 끝났거나, grid 끝에 tool/shell
                             `[y/n]` 프롬프트가 보임)
interrupted_transport       (turn이 error로 끝났거나 프로세스가 failed)
exited
```

**모든 변형에 생산자가 있어야 한다.** 생산자는 딱 둘 — turn signal에서 태어난
blocker(`derive_state::blocker_state`)와 live grid에서 스캔한
프롬프트(`overlay_blocked_state`). 생산자 없는 변형은 없느니만 못하다: main worker에게
caucus가 감지할 수단조차 없는 상태를 보고할 수 있다고 광고하는 셈이다. 새 상태는
그것을 만들어내는 신호와 *함께* 추가한다.

manifest에는 boot 단계가 없다. 패널이 coarse `spawning`인 동안(CLI가 아직
bracketed paste(`CSI ?2004h`)를 켜지 않아 입력 루프가 살아 있지 않은 동안)
`list_panels`·`wait`·transcript 행은 manifest 대신 coarse
`spawning`을 읽는다(`PanelState::manifest_reports_state`) — 그러지 않으면 막 띄운
패널이 `idle`로 보고된다.

파일 기반 `finished_cleanable` / `finished_pending_report`는 제거 — 라이브엔 응답
파일이 없다. turn signal 수신 = `idle`, 다음 `PromptDelivered`부터 다시 `working`.
`idle`을 settle시키는 producer는 이제 셋이다 — turn signal
(`record_turn_completed`), local-command completion
(`record_local_command_completed`), lost-turn 재조정
(`record_turn_reconciled`, §7.9 3층). 셋 다 `TurnReconciled`를 포함해 별개
lane event를 남기므로 어떤 것이 settle시켰는지 타임라인에서 구분된다.

`blocked_permission_prompt`: turn signal 없음 AND 패널 grid 끝에 tool/shell이 띄운
`Continue? [y/N]` 류 yes/no 프롬프트(`term::prompt_scan::scan_yes_no_prompt` —
화면 맨 아래 non-empty 줄 끝의 y/n 토큰에만 보수적으로 매치, 본문 중간의 `[y/n]`
언급은 무시). `awaiting_selection`과 동일 경로로 `list_panels` 시 `working`/`idle`
위에 덮어씌우고(`overlay_blocked_state`), 감시 중이면 `poll_round_blocked_panels`로
매 tick 감지해 main worker에 push한다. 자동 yes는 안 한다(위험) — main이 `send_keys`로 답한다.

`awaiting_selection`: 패널 grid에 AskUserQuestion 류 선택 메뉴(`❯` 커서 + footer
`Enter to select · ↑/↓ to navigate`)가 보일 때 — agent가 turn을 끝내지 않고 선택을
기다리며 멈춘 상태라 turn signal이 안 온다. `term::prompt_scan`이 메뉴를 파싱하고,
`list_panels` 읽는 시점에 `working`/`idle` 위로 덮어씌운다(더 강한 상태는 안 가린다).
이 패널이 감시 중이면 caucus가 매 tick `poll_round_blocked_panels`로 감지해
main worker에 push 알림을 보낸다(워커가 settle 못 하므로 — §4). main은 `read_menu`로
선택지를 읽고 `select_option(panel, n)`으로 답한다(caucus가 화살표 n칸 + Enter 주입);
자유 입력은 메뉴의 'type something' 옵션을 고른 뒤 `send_keys`. `list_panels` 표면 문자열은
이 §8.3 이름 그대로 `awaiting_selection` — 모든 state 문자열은 `DerivedState::as_str`(serde
snake_case와 동일, 테스트로 고정)을 단일 소스로 쓴다.

모델 주도 메뉴는 spawn 정책이 원천 차단하므로(§4 선택 프롬프트 엣지 — sub-agent에
`--disallowedTools AskUserQuestion` + 질문 계약 주입) 이 상태에 실제로 도달하는
것은 주로 하네스가 그리는 chooser(plan-mode 승인, codex 승인 프롬프트 등)다 —
감지·응답 경로는 그 fallback으로 유지된다.

**완료 신호는 패널의 모드가 정한다**(§7.11). Hook 모드 claude는 `Stop` hook이다.
Screen 모드 codex는 화면이다: `poll_lost_turns`가 쉬는 프롬프트를 보고 턴을
닫는다. codex에 주입하는 `-c notify=[...]`(`caucus signal codex-notify`, §8.1)의
`TurnSignal{Stop}`은 턴을 바꾸지 않고, 그 `last_message`·커밋·리마인더만 기록한다. grid 관찰이 상태에 영향을 주는 또 하나의
경로는 `overlay_blocked_state`(chooser / `[y/n]` — turn signal이 아예 안 오는
구간)이고, 이는 `derive_agent_state` 바깥에서 읽는 시점에 덮어씌운다.

### 8.4 derive 함수

```rust
fn derive_agent_state(
    status: &str,
    last_turn_signal: Option<&TurnSignal>,
    error: Option<&str>,
    blocker: Option<&LaneEventBlocker>,
) -> DerivedState
```

manifest만 보는 순수 함수 — turn signal 수신 시 재계산한다. grid에서만 보이는
차단 상태(§8.3의 `awaiting_selection` / `blocked_permission_prompt`)는 여기가
아니라 `overlay_blocked_state`가 읽는 시점에 얹는다.

### 8.5 패널 출력 캡처 — main worker가 화면을 경주하지 않게

**문제**: agent 출력은 빠르게 스크롤된다(툴 출력·diff·추론). main worker는
라이브로 화면을 보는 게 아니라 이산적인 MCP 호출로 동작하므로, `read_panel`이
보이는 grid(뷰포트 수십 줄)만 돌려주면 스크롤로 지나간 내용을 전부 놓친다.

**해결** — caucus는 main worker가 화면을 경주하게 두지 않는다:

1. **스크롤백 버퍼.** `term/`은 패널별로 뷰포트가 아닌 bounded 스크롤백 링을
   유지한다(zellij/tmux와 동일).
2. **턴 단위 출력 로그.** caucus는 패널 PTY 출력을 턴 경계로 구간해 append-only로
   캡처한다 — `PromptDelivered`부터 `TurnCompleted`까지가 한 턴.
   `.caucus/sessions/<id>/panels/<panel_id>.log`(메모리 링 + 디스크 spill). 배달이
   settle하면 caucus가 이 캡처에서 각 패널 결과를 모아 main 패널에 push하고(§4),
   main worker는 더 필요한 디테일을 `read_panel`로 자기 페이스로 읽는다 — 경주 없음.
   hook-reply 배달(§7.6)은 main의 캡처 턴을 턴 경계에서 다시 열어(`begin_turn`)
   이어지는 출력이 같은 턴 로그 규율 아래 계속 잡히게 한다.
3. **`read_panel` 모드.** MCP `read_panel` 툴은 `mode`를 받는다:
   - `screen` — 현재 보이는 grid
   - `scrollback` — 스크롤백 버퍼 전체
   - `since_last_turn` — 마지막 `PromptDelivered` 이후 출력 전체 ("이 agent가 방금
     한 일"의 자연스러운 단위)
   - `last_message` — turn signal이 실어온 agent 최종 메시지만(§7.4)
   - `turn` — 특정 과거 턴을 절대 0-based 인덱스(`turn` 인자)로. `since_last_turn`은
     항상 최신 턴만 주므로 이전 턴을 보려면 이걸 쓴다. 메모리 링을 벗어나 디스크로
     spill된 옛 턴은 (경계 없이 연결돼) 개별 인덱스로 못 꺼내며, 그 경우 에러로 알린다
4. **turn signal이 이미 결론을 실어온다.** Claude Stop hook payload는 최종
   assistant 메시지를 포함하므로(`last_message`), 대부분의 main worker 판단은
   터미널 스크래핑 없이 끝난다. `since_last_turn`은 중간 디테일(어떤 파일이
   바뀌었나, 툴이 무엇을 출력했나)이 필요할 때만 쓴다.

빠르게 지나가는 화면은 사람이 곁눈질로 보는 용도다. main worker의 진실 공급원은
caucus의 영속 캡처(스크롤백 + 턴 로그)다.

---

## 9. 모듈 구조

```
caucus/
├── Cargo.toml
├── README.md
├── docs/
│   ├── design.md            (본 문서)
│   ├── dmux-analysis.md
│   └── claw-code-analysis.md
├── roles/                   (system prompt templates)
└── src/
    ├── main.rs              (진입점: `caucus` = TUI 기동 / 비-TUI 서브커맨드 분기)
    ├── lib.rs               (라이브러리 노출, 테스트용)
    ├── cli.rs               (init/doctor/signal/role/ctl/sessions/resume/mcp-serve 비-TUI 서브커맨드 dispatch)
    ├── ctl.rs               (`caucus ctl`: 제어 소켓 콜 1회, reply 줄을 stdout에 그대로 출력)
    ├── a2a/                 (§13: model.rs = A2A 데이터 모델(ProtoJSON), store.rs = TaskStore, Task 상태의 단일 owner(I-11))
    ├── config/              (글로벌+프로젝트 config 병합, roles.toml 파싱)
    ├── session/
    │   ├── state.rs         (Session 상태머신, transition() 단일 owner)
    │   ├── id.rs            (ULID 발급)
    │   └── record.rs        (SessionRecord 영속화 — session.json, `caucus resume` 데이터 소스)
    ├── role/
    │   ├── registry.rs      (이름 → RoleSpec 조회)
    │   └── spec.rs          (RoleSpec: allowlist, prompt_template, permission_mode, agent_cli, model)
    ├── pty/                 (portable-pty 래퍼: 패널별 PTY spawn/read/write/resize/kill)
    ├── term/                (vte 기반 grid: `Perform` 구현, 셀 매트릭스, 스크롤백, OSC 알림 큐)
    ├── render/              (ratatui: 패널 레이아웃, reflow, 드로잉, focus 표시)
    ├── input/               (키 라우팅: `Ctrl-A` 프리픽스 키맵, focus·임의 키 → PTY, §9.2)
    ├── panel/
    │   └── lifecycle.rs     (Panel 구조체 + spawn/kill + 레이아웃 reflow, transition 단일 owner)
    ├── mcp/                 (main worker용 MCP 서버: 21개 툴 — send_keys/send_key/broadcast/ctrl_c/read_panel/spawn_role/kill_panel/restart_panel/list_panels/list_hosts/queue_tasks/collect_workers/stop_watching/read_menu/select_option/wait/delegate/task_reply/task_cancel/task_get/task_list)
    ├── signal/              (turn-signal 소켓 서버 + `caucus signal post` 클라이언트)
    ├── agent/
    │   ├── spawn.rs         (RoleSpec → 새 패널 + 새 AgentManifest)
    │   ├── manifest.rs      (AgentManifest 영속화: .json + .md 페어)
    │   ├── lane_event.rs    (LaneEvent enum + append)
    │   ├── lane_bus.rs      (persist된 lane event의 프로세스 broadcast — `subscribe_lane_events`의 소스, §8.2)
    │   ├── derive_state.rs  (status + turn signal + blocker → DerivedState)
    │   └── provenance.rs    (extract_commit_sha + git rev-parse → LaneCommitProvenance)
    ├── worktree/
    │   ├── manager.rs       (생성)
    │   └── cleanup.rs       (직렬 큐 + depth-desc 정렬, tokio::mpsc consumer)
    └── doctor.rs            (caucus 버전·PATH 바이너리 버전 일치·git·git-repo·claude/codex·hook 경로 실재 + 시그널 E2E 셀프테스트 + role allowlist `Task` 점검)
```

**폐기된 모듈**: `tmux/`(자체 멀티플렉서로 대체), `sentinel/`(turn-signal 소켓으로
대체), `status/poller`(라이브 turn signal로 불필요), `notify/`(소켓이 곧 알림),
`round/`·`consensus/`·`execute/lifecycle`(감시·병합·실행은 이제 caucus 모듈
lifecycle이 아니라 main worker가 MCP 툴로 라이브 수행). worktree 생성/정리만 모듈로 남는다.

### 9.1 모듈 owner 매트릭스 (불변식 enforcement)

| 자원 | 단일 owner | 규칙 |
|---|---|---|
| Session state 전이 | `session::state::transition()` | 다른 모듈은 event만 emit |
| Panel lifecycle 전이 | `panel::lifecycle::transition()` | 직접 status 변경 금지 |
| AgentManifest 작성 | `agent::manifest::write()` | 외부 직접 write 금지 |
| lane event publish | `agent::manifest::to_disk()` | 쓰기 성공 후 미발행분만. 다른 곳에서 `lane_bus::publish` 금지 |
| PTY 생성 / 종료 | `pty::Pty::spawn()` / `kill()` | 직접 `openpty`/`fork` 금지 |
| Panel 생성 / 종료 | `panel::lifecycle::spawn()` / `kill()` | 직접 PTY·패널 벡터 조작 금지 |
| Grid 변경 | `term::Grid` (`vte::Perform`) | PTY 바이트만 입력, 외부 직접 셀 변경 금지 |
| Turn signal 수신 | `signal::server::ingest()` | 직접 소켓 read 금지 |
| worktree 생성 | `worktree::manager::create()` | 직접 `git worktree add` 금지 |
| worktree 삭제 | `worktree::cleanup::enqueue()` | 직접 삭제 금지. 직렬 큐를 통해서만 |
| Notion / kodex 호출 | **caucus 안 함** | main worker만 자기 MCP로 호출 |

각 모듈은 외부에 노출하는 함수 외엔 `pub(crate)` 미만으로 잠금. Rust visibility로 강제.

**worktree 생성은 이벤트 루프 밖에서.** `worktree::manager::create()`가 단일
owner인 것은 그대로지만, `spawn_role(worktree=true)`의 `git worktree add`는 큰
repo·느린 디스크에서 수백 ms가 걸려 단일 스레드 이벤트 루프를 그 시간만큼 얼린다.
그래서 라이브 제어 소켓 경로는 이를 워커 스레드로 미룬다: 요청 빌드(저렴)만 루프에서
하고, `git worktree add`는 스레드에서 돌리며, MCP 툴 콜의 응답은 워크트리가 준비되고
패널이 뜬 *나중* tick에 `poll_pending_spawns`가 보낸다(`session::runtime::spawn_async`).
제어 프로토콜의 **지연 응답(deferred-reply)** 경로에는 이것과, 바쁜 패널을 대상으로 한
`wait`(`session::runtime::wait` — 패널이 `working`/`spawning`을 벗어난 tick이나 timeout에
`poll_waits`가 응답), 서브호스트에 패널을 띄운 `spawn_role`·`restart_panel`
(`session::runtime::host_spawn` — 그 호스트가 spawn에 답한 tick이나 `HOST_GIT_WAIT`에
`poll_host_spawns`가 응답)이 있다. 동시 같은-role spawn이 같은 브랜치명을 만들지
않도록, 시퀀스 번호는 완료된 spawn(`role_counts`)에 in-flight spawn(`pending_spawns`)을
더해 센다.

### 9.2 키맵 · 레이아웃 제어 · transcript 오버레이 · 스크롤백 페이저

caucus는 단 하나의 **프리픽스 키** `Ctrl-A`를 자기 명령용으로 예약한다. 그 외
모든 키 입력은 — `Ctrl-C` 포함 — 터미널 바이트로 인코딩되어 focus 패널의 PTY로
그대로 forward된다(§0 #11). 프리픽스 키맵은 `input::FocusRouter`가 소유한다:

| 키 | 동작 |
|---|---|
| `Ctrl-A` 다음 `n` / `→` | 다음 패널로 focus |
| `Ctrl-A` 다음 `p` / `←` | 이전 패널로 focus |
| `Ctrl-A` 다음 `q` | caucus 종료 |
| `Ctrl-A` 다음 `z` | focus 패널 zoom 토글 |
| `Ctrl-A` 다음 `t` | transcript 오버레이 토글 |
| `Esc` (오버레이 열림) | transcript 오버레이 닫기 |
| `Ctrl-A` 다음 `[` | focus 패널 스크롤백 페이저 열기 |
| (페이저 열림) `↑↓ k j` / `PgUp PgDn` | 한 줄 / 한 페이지 스크롤 |
| (페이저 열림) `g G` / `Home End` | 가장 오래된 / 최신 줄로 점프 |
| (페이저 열림) `/` | 스크롤백 검색 (입력 후 `Enter` 실행, `Esc` 취소) |
| (페이저 열림) `n` / `N` | 다음 / 이전 검색 매치로 점프 |
| (페이저 열림) `v` | 복사 모드 — 줄 선택 시작 |
| (복사 모드) `↑↓ k j` / `PgUp PgDn` / `g G` | 커서 이동 = 선택 확장 |
| (복사 모드) `y` / `Enter` | 선택 줄을 클립보드(OSC 52)로 복사 후 종료 |
| (복사 모드) `Esc` | 복사 모드 취소 |
| (페이저 열림) `Esc` / `q` | 페이저 닫기 |
| 마우스 휠 ↑ / ↓ | 라이브 뷰에선 ↑가 페이저를 연다(↓는 아무것도 안 함), 페이저 열림 시 `PgUp` / `PgDn` — 패널로는 가지 않는다 (`[settings] mouse`) |
| `Ctrl-A` 다음 `Ctrl-A` | 패널에 리터럴 `Ctrl-A` 전송 |

프리픽스는 소비된다 — `Ctrl-A` 다음 키는 명령을 선택하고 forward되지 않으며,
예외인 `Ctrl-A Ctrl-A`만 리터럴 `Ctrl-A`(0x01) 한 바이트를 패널로 보낸다.

**레이아웃 모드.** `render::LayoutMode`는 4종 — `Tiled`(기본) · `EvenHorizontal` ·
`EvenVertical` · `MainVertical`. 세션마다 하나로 고정된다: fresh 세션은
`[settings] layout`으로 고르고(§6), resume 세션은 레코드에 저장된 모드를 복원한다
(런타임 재배열은 없다). caucus는 패널 동적 spawn/kill 시 현재 모드로 reflow한다
(§0 #10).

**transcript 오버레이.** `Ctrl-A t`는 읽기 전용 팀 관찰 뷰를 토글한다 —
패널 위에 그려지는 bordered 박스로, 패널당 한 행(role · derived_state · 완료
턴 수 · worktree 브랜치 · agent 최종 메시지 첫 줄)을 보여준다(`render::TranscriptRow`).
오버레이는 입력을 가로채지 않는다 — 열려 있어도 `Esc` 외의 모든 키는 focus
패널로 그대로 통과하고, `Esc`만 오버레이를 닫는다.

**스크롤백 페이저.** `Ctrl-A [`는 focus 패널의 터미널 스크롤백(grid 링, 기본
10,000행, §8.5)을 tmux copy-mode 식으로 보여주는 읽기 전용 전체 화면 뷰를
연다(`render::draw_scroll_pager`, 스냅샷·윈도잉은 `runtime::ScrollState` +
순수 헬퍼 `render::scroll_window`). 진입 시 최신 줄에서 열리고 `↑↓ k j`(줄)·
`PgUp/PgDn`(페이지)·`g/Home`(최古)·`G/End`(최新)으로 이동, `Esc/q`로 닫는다.
transcript 오버레이와 달리 페이저는 입력을 **가로챈다** — 키는 스크롤만 구동하고
PTY로는 한 바이트도 가지 않는다(`FocusRouter::scroll_open` 게이트). 보여주는 것은
진입 시점의 *고정 스냅샷*이다 — 패널은 밑에서 계속 돌고, 새 출력은 페이저를 닫은
뒤에 보인다. 소스는 bounded grid 스크롤백이며, unbounded 턴 로그/디스크 spill
페이징(`Turn N` 구분자 포함)은 향후 확장이다.

**마우스 휠은 caucus의 것이다.** 패널로는 한 바이트도 가지 않으므로 send의 입력줄을
가져가지 않는다(§7.11 — 패널에 닿는 키는 모두 그 줄을 가져간다). 라이브 뷰에서 휠 ↑
노치는 focus 패널의 페이저를 연다 — tmux의 휠이 copy mode를 여는 것과 같다. 휠 ↓는
라이브 뷰 아래에 보여줄 것이 없어 아무것도 하지 않는다. 페이저가 열려 있으면 휠은 그
안의 `PgUp`/`PgDn`이고, close-confirm이 떠 있으면 삼켜진다
(`Multiplexer::handle_mouse` → `FocusRouter::route_wheel`, 결과는 caucus 명령뿐이다).

페이저 안에서 `/`는 대소문자 무시 부분일치 검색을 열고(`Enter` 실행, `n`/`N`로
매치 순회, 매치 줄 하이라이트), `v`는 줄 단위 **복사 모드**를 연다 —
vim visual-line처럼 커서를 움직여 선택을 확장하고 `y`/`Enter`로 선택 줄을
호스트 클립보드에 복사한다(`runtime::ScrollState::copy`). 복사는 OSC 52
escape(`ESC ] 52 ; c ; <base64> BEL`)를 호스트 터미널에 써서 이뤄지므로 SSH
너머에서도 동작하고 의존성이 없다 — 클립보드는 caucus가 아니라 터미널이
소유한다. 이는 마우스 캡처(`[settings] mouse`)가 켜져 네이티브 드래그-선택이
막혔을 때 복사 수단을 되돌려준다. OSC 52를 지원하지 않는 터미널은 시퀀스를
조용히 무시한다.

---

## 10. CLI surface

caucus는 이제 장기 실행 TUI다. 라이브 제어(`send_keys` / `spawn_role` …)는 **MCP
서버**로 main worker에 노출된다(§0 #4). 같은 툴을 셸·QA 스크립트에서 부르는 통로는
`caucus ctl` 하나다(§10.3). CLI는 기동·부트스트랩·hook·세션 inspect/resume용으로
축소됐다 — 옛 `session` / `round` / `execute` / `agent` / `watch` 서브커맨드군은 전부
폐기.

```
caucus                              # 풀스크린 멀티플렉서 TUI 기동 (현 git repo 기준).
                                    # main worker 패널 하나로 시작.
caucus --roles architect,backend,reviewer
                                    # 기동 시 초기 패널 구성까지 (생략 시 main worker 패널만)
caucus --topic "auth refactor"      # 세션 라벨 (caucus sessions 목록에 표시).
                                    # 생략 시 repo 디렉터리 이름이 기본값 (§3.1)
caucus --roles-file <file> [resume <id>]
                                    # role을 두 roles.toml 레이어 대신 이 파일에서 (§6).
                                    # 세션에 저장돼 resume이 같은 파일을 쓴다
caucus --sock <path> [resume <id>]  # 제어 소켓을 기본 temp 경로 대신 이 경로에 (§10.3).
                                    # 세션에 저장돼 resume이 같은 경로에 묶는다

caucus init [--install-hook]        # .caucus/ 생성. --install-hook 시
                                    # ~/.claude/hooks/caucus-turn-signal을 쓰고
                                    # Claude Stop hook을 ~/.claude/settings.json에 merge
caucus doctor                       # caucus 버전(PATH 바이너리와 일치 여부)·git·git-repo·claude/codex·claude 판(정보)·hook 경로 실재 + 시그널 E2E 셀프테스트 + role allowlist `Task` 점검
caucus role list                    # 알려진 role 나열
caucus role show <name>             # 한 role의 전체 spec 출력
caucus sessions [--format json]     # resume 가능한 세션 나열 (최신순; §3.1)
caucus resume <session_id>          # 영속된 세션을 복원해 TUI 재기동 (§3.1)
caucus gc [--older-than 7d] [--prune]
                                    # .caucus/sessions/ 의 오래된·비실행 세션 상태
                                    # (resume 레코드, 패널 로그, manifest) 정리.
                                    # --prune 없으면 dry-run; lock 잡힌 실행 중 세션은
                                    # 건너뜀; git 브랜치/worktree는 건드리지 않음.

caucus signal post --sock <s> --session <id> --panel <id> --kind stop
                                    # turn-signal hook이 호출 (사람은 안 침, 내부용)
caucus signal note [--kind progress|artifact|question] <body>
                                    # sub-agent가 턴 중에 호출 (§7.5). sock/session/
                                    # panel은 CAUCUS_* env에서 기본값
caucus task update <id> --state <state> [--text <line>] [--artifact <text>]... [--artifact-file <path>]...
                                    # 맡은 A2A Task를 보고 (§13.7). signal note처럼
                                    # signal 소켓에 한 줄(서브호스트도 같다).
                                    # sock/session/panel은 CAUCUS_* env.
                                    # 보고가 틀리면 2, 소켓에 못 닿으면 3

caucus mcp-serve --control-sock <p> [--caller <panel>]
                                    # main worker용 stdio MCP 서버; --caller는
                                    # 호출마다 `caller`로 찍는다. claude main은
                                    # 이 설정을 `--mcp-config` 인라인 JSON으로 받는다
                                    # (main worker의 Claude Code가 spawn, 내부용)
caucus ctl [--sock <p> | --session <id>] [--id <id>] [--caller <panel>] <method> [<params-json>]
                                    # 실행 중인 세션의 제어 소켓에 콜 1회 (§10.3).
                                    # --session 기본값은 CAUCUS_SESSION_ID, --sock이
                                    # 우선. reply 줄을 stdout에 그대로 출력.
                                    # A2A 메서드용으로 --caller를 `caller`에,
                                    # `A2A-Version: 1.0`을 serviceParams에 싣는다 (§13.4)
```

TUI 안에서 사용자는 main worker 패널과 대화하고, main worker가 MCP 툴로 sub-agent
패널을 조종한다. 사용자가 직접 패널 focus를 옮기고 키를 입력할 수도 있다(§0 #11).

### 10.1 exit code 규약

비-TUI 서브커맨드(`init` / `doctor` / `signal` / `role` / `ctl` / `sessions` / `gc`)에 적용:

- `0` — 성공
- `2` — 사용자 오류 (잘못된 인자 등; `ctl`은 에러 reply도 여기)
- `3` — 환경 오류 (git 없음, claude CLI 없음, `ctl`의 제어 소켓 연결 실패 등)
- `4` — caucus 상태 비정상 (manifest 손상 등) — `caucus doctor` 권유
- `1` — 예상 못한 실패 (panic 등). bug로 간주.

### 10.2 stdout / stderr

비-TUI 서브커맨드는 정형 데이터를 stdout(JSON, `--format json` 시), 사람 읽기
메시지를 stderr(텍스트)로 분리한다. TUI 모드에는 해당 없음 — 화면이 곧 출력이다.

### 10.3 제어 소켓 프로토콜

제어 소켓(`$TMPDIR/caucus-<session 끝 10자>-ctl.sock`, 또는 `caucus --sock <path>`로 준 경로)은 연결당
콜 하나, reply 한 줄의 줄 단위 JSON이다(`subscribe_events`만 reply 뒤에 이벤트 줄이 이어진다).
`mcp-serve`·`caucus ctl`·임의 스크립트가 같은 형식을 쓴다.
`--sock`은 클라이언트(빔라인 게이트)가 caucus를 띄우기 전에 설정에 경로를 적어 둘 수 있게 한다. 경로는
절대 경로로 session record에 남아 `caucus resume`이 `--sock`을 다시 주지 않으면 같은 경로에, 주면 새
경로에 묶는다. 경로를 고를 수 있으므로 묶을 때 그 자리에 있는 것은 caucus가 비정상 종료하며 남긴 소켓만
지운다: 다른 caucus가 응답하는 소켓이나 소켓이 아닌 파일이면 거부한다(`clear_stale`). `caucus ctl
--session`은 기본 경로를 계산하므로 `--sock`으로 띄운 세션에는 `caucus ctl --sock <path>`로 콜한다.

```
→ {"id":"a1","method":"read_panel","params":{"panel":"<id>","mode":"screen"}}
← {"id":"a1","result":{"type":"panel","text":"..."}}
← {"id":"a1","error":{"code":"failed","message":"no such panel: ..."}}
```

- `method`는 MCP 툴 이름, `params`는 그 툴의 인자 그대로다(없거나 `null`이면 인자
  없음). 디코딩은 메인 프로세스 한 곳(`ControlRequest::from_control_call`)에서만 하므로 MCP
  툴과 다른 클라이언트의 스키마가 갈라지지 않는다. 실행은 MCP 콜과 같은
  `drain_control` → `execute_control` 경로다.
- `id`는 필수 문자열이고 reply에 그대로 돌아온다. 콜로 읽히지 않는 줄이면 `id`를
  최대한 건져서, 못 건지면 `null`로 답한다.
- `result.type`: `ok` / `panel`(`text`) / `spawned`(`panel`) / `panels`(`panels`) /
  `subscribed`(`session_id`, `seq`, `panels`) / `a2a`(`response`).
- A2A 메서드(`SendMessage` …)와 `task_update`는 같은 줄에 `caller`·`serviceParams`를 더 싣는다 — §13.4.
- `error.code`: `invalid_request`(JSON 아님·한도 초과·`id` 없음·모르는 method·잘못된
  params — 아무것도 실행 안 됨), `failed`(실행했고 실패), `unavailable`(멀티플렉서
  종료 중이라 답 없음), `events_lost`(아래 구독이 링보다 뒤처짐),
  `condition_failed`(조건부 `send_keys`가 거부됨 — `state`·`role`을 함께 싣는다). A2A 오류 코드
  (`task_not_found` …)는 §13.4.

**paste 본문에는 ESC가 없다.** 패널에 쓰는 텍스트는 모두 `lane::step`의 `paste`를 지나고,
bracketed paste로 감쌀 때 본문의 ESC는 보이는 `␛`(U+241B)로 쓴다. 보내는 쪽이 누구든 본문 안의
`ESC[201~`로 paste를 일찍 닫고 나머지를 키 입력으로 넣을 수 없다. 키는 `send_key`·`ctrl_c`·
`select_option`만 보낸다.

**조건부 `send_keys`.** `if_state`(상태 이름 배열, 비면 안 됨)·`if_role`(문자열) 중
하나라도 주면 그 패널이 `list_panels`의 `state`·`role`로 조건을 만족할 때만 쓴다.
판정과 쓰기는 모든 패널 입력을 직렬화하는 이벤트 루프의 같은 `lane::step` 안에서
일어나 사이에 패널이 바뀔 수 없다. 조건은 받아들일 때가 아니라 텍스트를 쓰는 때에
한 번 판정한다(§7.11 입력 lane). 턴은 텍스트가 PTY에 실제로 쓰일 때 열린다 — 기다린
send가 거부되면 열린 턴도 없다. bracketed paste에서 따로 보내는 제출 `\r`은 조건을
다시 보지 않는다. paste를 쓴 화면과 지금 화면이 다를 때만 쥔다 — `\r`이 옵션을 고르기
때문이다. 입력줄에 쓴 paste 위로 선택 메뉴가 뜨면 메뉴가 닫힐 때까지 얼마든 쥐고, 닫히면
쓴다. 메뉴에 쓴 답이면 그 메뉴가 닫힌 뒤 2분(`ENTER_HOLD_LIMIT`)까지 쥐고, 시간이
지나면 `\r`을 버리고 `failed`로 알린다(텍스트는 메뉴와 함께 사라졌다). caucus는 자기
텍스트를 입력창에 남기지 않는다. `\r`이 빚진 동안 사용자가 그 줄에 `\r` 말고 다른 키를
치거나 붙여 넣으면 그 줄은 통째로 사용자의 것이 되고, send는 제출되지 않은 것으로
실패한다(`failed`; caucus 안에서는 `ControlResponse::Unsubmitted`). 그 paste가 연 턴은
그 자리에서 닫히고(`TurnReconciled`), 그 paste가 무장한 watch는 — 패널이 이미 일하던 중이라 턴을
열지 않았어도 — 거두며(`disarm_worker_watch`), marker 기록도 지운다 — 사용자가 나중에 그 줄을
제출하면 submit hook이 그 marker를 이름 대도 기록이 없으니 사용자의 Work 턴이다.
그 줄의 맨 `\r`은 누가 눌렀든 그 send의 Enter다. `ctrl_c`는 그 줄을 지우고 send를
`failed`(interrupted)로 답한다. Enter 없는 send는 쓴 그대로 사용자에게 넘긴다. 쥔 `\r`
뒤의 send는 기다린다. reply는 입력이 `\r`까지 다 쓰였을 때 `ok`, 텍스트를 쓰기 전에
거부되면 그때의 상태로 `condition_failed`(아무것도 쓰지 않음)다. 패널이 사라지거나 종료하거나
caucus가 종료하면 `failed`로 답한다.

```
→ {"id":"g1","method":"send_keys","params":{"panel":"<id>","text":"[gate] …","enter":true,
    "if_state":["idle","working"],"if_role":"bl-main"}}
← {"id":"g1","error":{"code":"condition_failed","message":"…","state":"awaiting_selection",
    "role":"bl-main"}}
```

**watch 없는 `send_keys`.** `watch`(불리언, 기본 `true`)를 `false`로 주면 그 send가 여는
턴은 watch를 무장하지 않아, 턴이 끝나도 main에 아무것도 가지 않는다. 그 턴을 도는 패널은 main을
stranded로 만들지도 않는다(§13.7). 에이전트 lane에
`/clear`나 알림을 치는 게이트 같은 클라이언트를 위한 것이다. 패널에 이미 있는 watch(앞선
프롬프트나 `queue_tasks`로 main이 둔 것)는 그대로 남는다. 불리언이 아닌 값은 거부한다.
send의 종류(`Submission::Unwatched`)는 그 send가 여는 턴마다 따라간다. marker가 있는 send는
submit hook이 marker로 이름 대고, marker가 없는 send(`/clear` 같은 slash 명령, `!` 줄)는
Enter의 입력 offset으로 찾는다: send를 이름 대지 않는 submit은, 그 hook이 불리기 전에 마지막으로
쓰인 Enter가 marker 없는 send의 것일 때만 그 send의 것이다. 그 뒤에 다른 줄(사용자의 줄 포함)이
들어갔거나 offset을 모르면 전처럼 Work 턴이다. 그 기록은 Enter 뒤에 불린 그 claude의 첫
hook(submit, Stop, lifecycle)이 끝낸다 — caucus가 낸 local command를 끝내는 규칙과 같고, 같은
곳(`hook_came`, `SendBook::hook`)이 한다. 그래서 hook을 내지 않는 줄(`/model`)의 기록도 나중 줄의
submit이 가져가지 못한다. 메뉴에 쓴 답은 submit hook이 없으니 기록하지 않는다.

```
→ {"id":"g2","method":"send_keys","params":{"panel":"<id>","text":"/clear","enter":true,
    "watch":false}}
← {"id":"g2","result":{"type":"ok"}}
```

`subscribe_events`(params 없음)만 연결을 유지한다. MCP 툴이 아니라 제어 소켓에서만
부를 수 있다. reply의 `panels`는 `list_panels` 행, `seq`는 그 행이 반영한 마지막
이벤트 번호이고, 이후 `seq`가 그보다 큰 이벤트가 한 줄씩 온다. `session_id`는 이 세션의
id로, lane event의 `session_id`·shim의 `CAUCUS_SESSION_ID`와 같다 — 행에는 없으므로
행을 세션과 묶으려는 클라이언트는 여기서 읽는다.

```
→ {"id":"s1","method":"subscribe_events"}
← {"id":"s1","result":{"type":"subscribed","session_id":"…","seq":4,"panels":[...]}}
← {"id":"s1","event":{"type":"panel_updated","seq":5,"panel":{...}}}
← {"id":"s1","event":{"type":"panel_removed","seq":6,"panel_id":"<id>"}}
← {"id":"s1","error":{"code":"events_lost","message":"..."}}
```

- 이벤트는 행 단위 최신값이다. 새로 생겼거나 바뀐 행은 행 전체를 담은
  `panel_updated`, 사라진 행은 `panel_removed`. snapshot에 `seq` 순으로 적용하면
  현재 행이 되고, `seq`는 빈틈 없이 1씩 는다.
- 멀티플렉서는 구독자가 있을 때만 매 루프 턴 끝(`publish_panel_events`)에
  `list_panels` 행을 직전 행과 비교해 발행한다. 구독 콜은 큐에 넣기 전에 broadcast를
  구독하고 snapshot 직전에 한 번 발행하므로, snapshot과 첫 이벤트 사이에 빠지는
  이벤트가 없다. snapshot `seq` 이하 이벤트는 서버가 버린다.
- broadcast 링은 이벤트 512개(`EVENT_RING`)다. 그보다 뒤처진 구독자는 따라잡을 수
  없으므로 `events_lost` 에러 한 줄을 받고 연결이 닫힌다. 클라이언트는 다시 구독해
  새 snapshot에서 시작한다.
- 클라이언트가 연결을 닫거나 write 쪽을 닫으면(half-close 포함) 구독이 끝난다.

`subscribe_lane_events`(params 없음)도 연결을 유지하고 MCP 툴이 아니다. 행 최신값이
아니라 이 세션이 persist하는 lane event(§8.2)를 하나씩 흘린다 — 감사 로그처럼 timeline
전체가 필요한 클라이언트용이다.

```
→ {"id":"l1","method":"subscribe_lane_events"}
← {"id":"l1","result":{"type":"ok"}}
← {"id":"l1","event":{"session_id":"…","panel_id":"…","agent_id":"…","agent_name":"worker-1",
    "role":"worker","label":"fft-a","index":3,"lane_event":{"kind":{"kind":"turn_completed"},"ts":"…"},
    "transcript_path":"/…/conv.jsonl","host":"local"}}
← {"id":"l1","error":{"code":"events_lost","message":"..."}}
```

- `label`은 그 패널이 spawn 때 받은 label(§6)이고, 없으면 `null`이다. `list_panels` 행의 `label`과 같다.
- `index`는 그 agent timeline에서의 위치(`Started`가 0)로 agent마다 빈틈이 없다.
  `lane_event`는 manifest JSON의 `lane_events` 항목과 같은 모양이다.
- `transcript_path`는 그 event가 persist될 때 manifest가 알던 트랜스크립트 경로다.
  `turn_completed`에서는 방금 끝난 턴의 트랜스크립트라, 클라이언트는 그때 스냅샷을 뜬다.
- `host`는 패널이 도는 호스트(`list_hosts` 이름, 이 머신이면 `"local"`)이고
  `transcript_path`는 그 호스트의 경로다. manifest가 패널을 설치할 때 PTY에서 받아
  적어 둔다.
- 구독 콜은 큐에 넣기 전에 lane bus를 구독하고 멀티플렉서는 `ok`로만 답한다(snapshot
  없음). 구독 이전 event는 재생하지 않는다 — manifest JSON에 있다.
- bus는 4096개(`BUS_CAPACITY`)다. 뒤처지면 `events_lost` 한 줄 뒤 연결이 닫히고,
  클라이언트는 다시 구독한 뒤 agent별 다음 `index`부터 manifest JSON으로 메운다.

---

## 11. main worker 워크플로 (실제 사용 시나리오)

사용자는 caucus TUI를 띄우고 **main worker 패널과 자연어로 대화**한다. main
worker는 작업을 sub-task로 분해해 — 간단한 건 자기 패널에서 직접 처리하고,
병렬화 이득이 있는 건 MCP 툴로 sub-agent 패널을 띄워 분배·관리·병합한다. main
worker는 `Task` 류 in-session sub-agent를 절대 쓰지 않는다 — 모든 sub-agent는
`spawn_role`로 만든 관찰 가능한 패널이다(§0 #13).

### 시나리오: "epics-archiver의 write_loop를 리팩토링하자"

```text
$ cd ~/codes/archiver-rs && caucus
  → caucus TUI 기동. main worker 패널 하나.

사용자 → main worker 패널: "write_loop를 모듈 3개로 쪼개서 다시 짜자."

main worker: 작업을 sub-task로 분해 —
  - 간단·순차 부분(설계 스케치, 인터페이스 정의)은 자기 패널에서 직접 처리.
  - 모듈 3개 구현은 서로 독립적 → 병렬화 이득. sub-agent로 fan-out.

main worker → MCP (병렬 sub-agent 3개 spawn — 각자 worktree 격리):
  spawn_role(role="worker", worktree=true, model="sonnet")  → {panel=W1, worktree=...}
  spawn_role(role="worker", worktree=true, model="sonnet")  → {panel=W2, worktree=...}
  spawn_role(role="worker", worktree=true, model="sonnet")  → {panel=W3, worktree=...}
  → caucus가 패널 3개 추가, 레이아웃 reflow.

main worker → MCP (sub-task 배분 — 각 텍스트는 main worker가 직접 작성):
  send_keys(panel=W1, text="<모듈 A 구현 지시 + 인터페이스>", enter=true)
  send_keys(panel=W2, text="<모듈 B 구현 지시 + 인터페이스>", enter=true)
  send_keys(panel=W3, text="<모듈 C 구현 지시 + 인터페이스>", enter=true)

  (각 패널 sub-agent가 코드 작성 + 커밋 → Stop hook turn signal → caucus idle 표시)

main worker → MCP (모니터링):
  list_panels()
  # → {W1:"idle", W2:"idle", W3:"working"}
  ...W3까지 idle 되면:
  read_panel(W1, mode="since_last_turn"); read_panel(W2, ...); read_panel(W3, ...)
  → main worker가 각 sub-agent 결과(commit 포함)를 읽고 병합 판단.

main worker: 어려운 sub-task 하나가 막혔으면 specialist 힌트로 재시도 —
  spawn_role(role="serious-reviewer", model="opus")  # 까다로운 검토는 specialist로

  # 토큰이 커진 패널은 main worker 판단으로 정리:
  send_keys(panel=W1, text="/compact", enter=true)
  # 더 이상 필요 없는 패널:
  kill_panel(W1)

main worker → 사용자: "모듈 3개 구현 완료, worktree 브랜치 <a>/<b>/<c>.
                       병합할까요?"

main worker → (자기 MCP 툴박스로) Notion / kodex 동기화 — caucus 코어는 모름.
```

**caucus 코어는 Notion/kodex를 모른다.** main worker Claude가 자기 MCP 툴박스로
처리한다. 모든 sub-agent가 화면에 보이는 패널이고, main worker의 모든 제어가 MCP
툴 한 줄씩으로 일어나 사용자가 흐름 전체를 관찰할 수 있다는 점이 이 워크플로의
핵심이다.

---

## 12. 불변식 (CLAUDE.md 스타일)

각 불변식은 owner + 강제 메커니즘 명시.

### Invariant I-1: Session 상태 전이는 단일 owner를 통해서만
- **Owner**: `session::state::transition()`
- **MUST**: 모든 상태 전이는 이 함수를 거침.
- **MUST NOT**: 다른 모듈이 `session.state =` 직접 변경.
- **Enforcement**: `Session.state` 필드는 `pub(crate)`, mutate 함수 `pub(crate) fn`. 외부 crate는 못 건드림.
- **Tests**: 전이 함수에 모든 합법 전이 + 모든 불법 전이(reject) 테스트.

### Invariant I-2: Manifest write는 단일 owner를 통해서만
- **Owner**: `agent::manifest::write()` (and `dedupe_superseded_commit_events` 내부에서만 호출됨)
- **MUST**: LaneEvent append든 status 변경이든 manifest 변경은 이 함수만.
- **MUST NOT**: 다른 모듈이 manifest JSON 직접 write.
- **Enforcement**: `AgentManifest` 필드 `pub(crate)`, `to_disk()` 메서드만 `pub(crate)`. 다른 코드는 mutable borrow 못 가짐.
- **Tests**: concurrent append (두 LaneEvent가 동시에) 시 마지막 write가 모두 반영되는지 (read-modify-write 순서 보장).

### Invariant I-3: Worktree 삭제는 cleanup queue를 통해서만
- **Owner**: `worktree::cleanup::enqueue()` → `worktree::cleanup::run_one()`
- **MUST**: `git worktree remove`는 cleanup task 안에서만.
- **MUST NOT**: ad-hoc `git worktree remove` 호출 금지.
- **알려진 예외**: `worktree::manager::reconcile_stale()` (`tui.rs`의 resume 경로) — 같은
  브랜치를 새 경로에 `attach()` 하기 직전에 stale 체크아웃이 **동기적으로** 사라져야 하는데,
  비동기 cleanup queue는 그 순서를 보장하지 않는다. 따라서 삭제 주체는 둘이고, I-8은 두 곳
  모두에서 강제된다.
- **Enforcement**: `worktree::cleanup::run_one()`은 module-private. 외부는 `enqueue()`만 호출 가능.
- **Tests**: nested worktree 시나리오에서 depth-desc 순서로 삭제되는지.

### Invariant I-4: caucus 코어는 Notion / kodex 호출 금지
- **Owner**: (없음 — 부재가 invariant)
- **MUST**: caucus crate의 `Cargo.toml`에 `reqwest`, `tonic`, `kodex` 등 외부 sync용 dep 없음.
- **MUST NOT**: 어느 코드 경로도 외부 sync API 호출.
- **Enforcement**: `Cargo.toml` deny 리스트 + CI에서 `cargo tree | grep -E "(reqwest|tonic)"` 가 비어있는지 검사.

### Invariant I-5: Panel·PTY lifecycle은 단일 owner를 통해서만
- **Owner**: `panel::lifecycle` (spawn/kill), `pty::Pty` (PTY 생성/종료)
- **MUST**: PTY spawn/kill, 패널 추가/제거는 이 모듈만 수행.
- **MUST NOT**: 다른 모듈이 직접 `openpty`/`fork`를 호출하거나 패널 벡터를 mutate.
- **Enforcement**: `pty` / `panel` 내부 타입은 `pub(crate)`, 생성자 비공개.
- **Tests**: 동적 spawn/kill 후 레이아웃 reflow 일관성, PTY fd 누수 없음.

### Invariant I-6: Turn signal은 signal::server만 ingest — 그리고 응답도 server만 write
- **Owner**: `signal::server::ingest()`
- **MUST**: 소켓에서 온 turn signal은 이 함수만 파싱하고 manifest에 반영.
  `wants_reply` 연결(§7.6)의 응답 라인도 server만 쓴다 — 런타임은 oneshot
  `StopDirective`로 의도만 전달하고, 와이어 직렬화·타임아웃 fail-open
  (`HOOK_REPLY_WAIT`)은 server가 한 곳에서 처리한다.
- **MUST NOT**: 다른 모듈이 turn-signal 소켓을 직접 read/write.
- **Enforcement**: 소켓 listener는 `signal::server` 내부에만 존재. 런타임에는
  소켓 핸들이 아예 넘어가지 않는다 — `SignalEnvelope`의 oneshot sender뿐.
- **Tests**: 동시 turn signal 수신 시 순서·manifest 반영 보장; deliver 지시가
  응답 라인이 되는지; sender drop·타임아웃이 allow 라인이 되는지.

### Invariant I-7: 중첩 sub-agent 금지 — 모든 팀원은 패널
- **Owner**: (없음 — 부재가 invariant, §0 #13)
- **MUST**: 모든 agent는 caucus가 spawn한 패널에서만 존재. 위임은 `spawn_role`로.
- **MUST NOT**: 어떤 role의 `allowed_tools`에도 `Task`를 포함. agent가 in-session sub-agent를 띄움.
- **Enforcement**: role 로더가 `Task`를 거부, `caucus doctor`가 role 정의의 `Task`를 경고.
- **Tests**: `Task` 포함 `roles.toml` 로드 시 거부/경고되는지.

### Invariant I-8: `--force` worktree 삭제는 미커밋 작업을 파괴하지 않음
- **Owner**: `worktree::manager::salvage_uncommitted_work()` — force-remove 하는 두 함수
  (`worktree::cleanup::salvage_before_removal()`, `worktree::manager::reconcile_stale()`)가
  모두 이 함수를 거침. I-3가 삭제를 cleanup queue로 모으지만 `reconcile_stale`(crash/resume
  재부착)은 별도 삭제 주체이므로, 두 곳 다 명시적으로 지킨다.
- **MUST**: `git worktree remove --force` 이전에 dirty worktree는 자기 브랜치에 커밋된다.
  깨끗하거나 salvage된 worktree만 삭제 가능.
- **MUST NOT**: salvage에 실패한 worktree를 삭제. 남겨진 worktree는 손으로 복구 가능하지만
  force-remove된 것은 복구 불가 — 실패 시 디스크에 남긴다.
- **예외 (보존할 것이 없는 경우)**: 같은 job이 브랜치까지 지우는 spawn-failure 경로
  (`branches_to_delete`) — 곧 삭제될 브랜치에 커밋해도 보존되지 않고, 그 worktree는 agent에게
  넘어간 적이 없다. dirty + detached HEAD는 커밋을 얹을 브랜치가 없으므로 삭제하지 않고
  `WorktreeError::DirtyDetachedHead`로 실패한다.
- **Enforcement**: `salvage_before_removal()`이 `Err`를 반환하면 `run_one()`은 해당 경로를
  `continue` 하여 remove를 건너뛴다. salvage 결과는 `CleanupSummary.salvaged_worktrees`로
  호출자에게 보고되어 조용히 일어나지 않는다.
- **Tests**: dirty → 브랜치에 커밋 후 삭제(삭제 후 `git ls-tree <branch>`로 파일 존재 확인);
  clean → 빈 salvage 커밋 없이 삭제(브랜치 tip 불변); dirty + 브랜치 삭제 예정 → salvage 없이
  삭제; dirty + detached HEAD → 삭제 거부, 디렉터리 잔존.

### Invariant I-9: 감시 중인 워커의 기여는 정착 순간에 latch 된다
- **Owner**: `Multiplexer::poll_worker_watch()` — `WorkerWatch.settled` / `.captured`의 유일한 writer.
- **MUST**: 패널이 이 watch에 대해 정착하는 (working/spawning을 벗어났고 backlog가 비었거나
  terminal) **첫 tick**에, 그 시점의 결과를 `read_mode`로 읽어 `captured`에 넣고 `settled`에
  등록한다. 이후 그 패널의 상태나 출력은 watch의 due 판정에도, 배달되는 기여에도 영향을 주지
  않는다.
- **MUST NOT**: 배달 시점에 패널을 다시 읽거나(`worker_contribution`), 라이브 상태로 워커의
  준비 여부(`watch_ready`)를 다시 판정하지 않는다 — 정착은 latch로 고정된다.
- **왜**: 배달은 *메인* 패널이 idle이 되어야 일어나므로 정착과 배달 사이 간격은 무한정 커질 수 있다.
  그 창에서 정착한 패널의 턴을 다시 여는 경로(MCP `send_keys`, auto-answer `select_option`, 사용자가
  패널에 친 Enter, 그리고 **남은 백그라운드 셸이 끝나 CLI가 스스로 새 턴을 시작하는 것**)가 존재한다.
  라이브 판정은 이때 (1) 끝난 작업을 다시 미정착으로 되돌리고, (2) 패널이 `Working`이라는 이유로
  읽기를 건너뛰어 완료된 작업을 "still working, no output captured"로 배달하며, (3) `last_message`를
  뒤늦은 턴의 잡담("nothing new came out of it")으로 덮어썼다.
- **MUST NOT (정착 트리거)**: 턴을 **연 주체만** 그 턴을 닫는다. `poll_worker_watch`는 패널이
  `Working`을 벗어난 것만 보고 정착시키므로, 자기가 열지 않은 턴을 닫는 경로는 곧 오탐 latch다.
  두 경로가 이를 위반했다.
- **MUST (큐에 넣은 프롬프트)**: 턴이 이미 열려 있는 패널에 프롬프트를 보내면 agent CLI가
  **큐에 넣을 뿐** 턴을 시작하지 않는다 — `begin_turn`은 no-op, `arm_worker_watch`도 이미 감시
  중이라 no-op이므로 caucus에는 그 프롬프트의 흔적이 남지 않았다. 그래서 **앞선 턴의 Stop**이
  큐에 대기 중인 프롬프트의 경계로 오인되어, 패널이 `Idle`이 되고 watch가 앞 턴 출력을 latch해
  main에 배달했으며(오탐), 배달로 watch가 소멸해 **뒤 프롬프트의 진짜 결과는 영영 보고되지
  않았다**. Hook 모드 패널(§7.11)에서는 Stop이 아직 받았다고 보고하지 않은 caucus
  send(`sends`의 `Entered` 기록)가 이를 닫는다: 그것이 남으면 그 경계는 턴 사이가 아니라
  **큐에 대기 중인 프롬프트 사이**이므로, 패널을 `Working`으로 유지하고 capture turn을 즉시
  다시 연다(열린 턴이 없으면 `OutputCapture::push`가 바이트를 버려 뒤 프롬프트의 출력이
  사라진다). Screen 모드 패널에는 턴을 닫는 hook이 없다: 턴은 화면이 쉬는 프롬프트를 보일
  때까지 열려 있고(`poll_lost_turns`), 큐의 프롬프트를 도는 동안 화면은 쉬지 않는다.
- **MUST NOT (로컬 커맨드)**: 로컬 슬래시 커맨드(`/compact`, `/clear`)의 lifecycle 훅
  (`close_local_command`)은 턴도 패널 상태도 건드리지 않는다. Hook 모드 패널(§7.11)에서는
  claude가 그 커맨드를 — 손으로 친 것이든 caucus가 보낸 것이든 — 제출하지 않아 열린 턴이
  없으므로 완료(`LocalCommandCompleted`)만 기록한다. Screen 모드 패널에서는 아무것도 하지
  않는다. 훅이 턴을 닫으면 compact 진행 중
  도착해 CLI 큐에 대기 중인 프롬프트의 턴을 compact 완료가 닫아버리고, watch는 그 프롬프트가
  하지도 않은 작업의 **직전 턴 출력**을 latch해 main에 배달한다(실제 발생한 오탐).
- **Enforcement**: `WorkerWatch.settled` / `.captured`는 private 필드이고 `poll_worker_watch`만
  쓴다. `watch_ready`는 latch(`settled`)와 정체 경보 시계(`stall`)만 읽고 `self.panels`의 상태로
  재판정하지 않는다(gone 판정 제외). `stall`은 `poll_worker_watch`(패널 grid generation이 바뀌면
  재무장), `after_handoff`(경보를 넘기면 `Alarmed`), `queue_tasks`의 `fallback_secs`(창 재설정)만
  쓴다 — 그래서 화면이 움직이는 패널은 경보가 없고, 한 번의 침묵에는 경보가 한 번뿐이다. lane의
  로컬 커맨드 표시는 `step`만 바꾼다: hook 모드 패널에 hook이 닫는 로컬 커맨드를 제출한
  `\r`을 쓸 때 켜고, 그 `\r` 뒤에 발화한 `Event::Hook`(그 claude의 아무 hook —
  `Multiplexer::hook_came`), 쓰인 Esc·Ctrl-C, `COMMAND_LIMIT`, 패널을 잃은 것에 끈다.
  Hook 모드 패널의 `\r`은 `apply_write`에서 턴을 열지 않는다. `sends` 기록은 paste가 만들고,
  그것을 받았다고 보고한 Stop, 대화의 변경, `reconcile_lost_turn`만 지우며, `detach_panel`에서
  패널과 함께 사라진다.
- **Tests**: latch 후 패널을 다시 `Working`으로 깨워도 watch가 미정착으로 돌아가지 않고 기여가
  남는지; latch 후 도착한 `Stop` 훅이 리포트의 `last_message`를 덮지 못하는지; 정체 경보가 와도 backlog가
  유지되고 다음 idle에 급여되는지. Stop이 보고하지 않은 send의 경계마다 한 케이스씩 — 남은
  것이 있을 때(첫 Stop은 정착시키지 않고 capture turn을 다시 연다)와 없을 때(큐 프롬프트 자신의
  Stop이 정착시킨다); Hook 모드 claude에 손으로 친 `/compact`가 턴을 열지 않고 그 `PostCompact`가
  완료를 기록하는지.

### Invariant I-10: 감시 중인 각 워커는 정확히 한 번 배달된다 (push, pull 또는 hook-reply)
- **배리어 없음(streaming)**: watch는 패널 하나짜리다. 한 워커가 정착(I-9로 latch)하는 즉시
  그 워커의 기여가 배달 대상이 되고, 다른 워커의 watch는 그대로 살아 있다. 조기 완료 워커는
  최후미 워커를 기다리지 않는다. 같은 tick에 준비된 워커들의 기여는 push 하나에 함께 실린다 —
  push마다 main 턴이 열려 main 컨텍스트 전체를 다시 읽기 때문이다.
- **구조적 정확히-한-번**: 배달 원장(`delivered` 집합) 자체가 없다. **정착한 워커의 배달 = watch
  제거**(`after_handoff`; 정체 경보 중간 통지는 watch를 남기고, 화면이 다시 바뀔 때까지 경보를 끈다)이므로
  이미 배달된 워커는 물어볼 watch가 존재하지 않는다 — 중복 배달이 표현 불가능하다.
  `watch_ready`(정착했거나 정체 경보 due)가 배달 대상을 고르고, `render_watch_delivery`가 그
  워커 한 명의 assemble + spill(`rounds/<panel>-<n>.md`) + summary의 유일한 지점이다.
- **MUST**: 세 배달 경로 모두 배달과 watch 제거를 같은 지점에서 한다 — **push** =
  `poll_worker_watches()` (메인 패널이 idle일 때 그 tick에 준비된 워커를 모두 메시지 하나로 타이핑해
  넣고, 확인된 전송에서만 그 watch들을 버림), **pull** = `collect_workers()` (준비된 워커를 모두 스트림으로 반환하며
  그 watch들을 버리고, 남은 워커는 상태 텍스트와 함께 계속 감시), **hook-reply** =
  `take_ready_round_deliveries()` (§7.6 — main의 Stop hook 응답에 준비된 워커들의 배달을 실음;
  push와 같은 `watch_ready` 판정을 쓴다).
- **MUST NOT**: hook-reply가 꺼낸 배달을 oneshot send 실패 시 조용히 버리지 않는다 — 그 watch는
  이미 제거됐으므로 키스트로크 fallback, 최후에는 `dropped-rounds.log`로 반드시 어딘가에
  착지시킨다. main이 이미 나갔으면 준비된 워커를 `dropped-rounds.log`로 흘리고 watch를 버린다.
- **왜**: push는 메인 패널이 idle일 때만 착지한다 — 즉 메인 워커가 **턴을 끝낸 뒤에만**. 턴 안에서
  기다리며 폴링하는 메인 워커는 내내 `Working`이므로 push는 영원히 못 온다: 메인은 결과를 기다리고
  결과는 메인이 기다림을 멈추기를 기다린다. `fallback_deadline`은 이 라이브락을 못 끊는다 — 그것은
  워커를 *due*로 만들 뿐 *deliverable*로 만들지 않는다. pull이 구조적으로 끊는다.
- **Enforcement**: `watches`는 private 필드이고, 소진은 세 경로의 배달 지점에서만 일어난다. 셋 다
  같은 이벤트 루프 스레드에서 실행되므로 (signal drain → control drain → poll) 겹칠 수 없다.
  poll이 watch를 잠시 꺼내 도는 동안에는 `watched_in_flight`가 그 패널을 계속 "감시 중"으로
  보이게 해, poll 안에서 일어나는 백로그 급여(`note_prompt_delivered` 재진입)가 같은 패널에
  두 번째 watch를 무장하지 못하게 한다. 사라진(gone) 패널은 `retire_gone_round_panels`가 조용히
  watch를 버려 영원히 남지 않게 한다.

### Invariant I-11: Task 상태는 caucus 하나가 쓴다
- **Owner**: `a2a::store::TaskStore` — `Multiplexer`가 하나만 갖는다(§13).
- **MUST**: Task 생성·상태 전이·메시지 추가·Artifact 추가·패널 id 이전은 `TaskStore` 메서드로만
  한다. 메서드는 디스크에 먼저 쓰고, 성공한 뒤에만 메모리를 바꾸며, 바뀐 것을 A2A
  `StreamResponse` 목록으로 돌려준다. 그 목록을 이벤트 피드에 내고 전달·task watch를 무장하는
  것은 `Multiplexer::apply_task_delta` 하나다.
- **MUST NOT**: 끝난 Task(COMPLETED·FAILED·CANCELED·REJECTED)를 바꾸지 않는다. 맡은 패널이 아닌
  주체의 상태 보고, 맡긴 쪽·사용자가 아닌 주체의 취소·이어지는 메시지를 받지 않는다. 패널의
  화면이나 마지막 메시지를 Task 결과로 쓰지 않는다.
- **Enforcement**: 저장소 항목은 `Open`/`Closed` 두 타입이고 상태를 바꾸는 메서드는 `Open`에만
  있다. 끝난 상태로 가는 전이는 `Open`을 소비해 `Closed`를 만든다 — `Closed`에는 바꾸는 메서드가
  없다. 맡은 패널의 보고 타입(`Report`)에는 SUBMITTED·CANCELED가 없다: SUBMITTED는 생성자만,
  CANCELED는 `cancel`만 만든다. 필드는 `a2a::store` 밖에서 private이고 밖으로는 A2A `Task` 복사본만
  나간다.
- **Tests**: 합법 전이 전부와 불법 전이(끝난 Task에 보고·메시지·취소, 다른 패널의 보고, 맡은
  패널의 취소) 거부; 디스크 쓰기 실패 시 상태 불변; 다시 읽은 저장소에서 같은 전이가 같은 답.

### 스코프 안에 들어 있는 것 (v0 + v1)
- caucus 멀티플렉서 TUI — 풀스크린, 패널별 PTY(`portable-pty`), `vte` 기반 grid, `ratatui` 렌더
- 패널 동적 spawn / kill + 레이아웃 reflow
- 입력 라우팅 — focus 패널 전환, `Enter` / `Ctrl-C` / 임의 키, 완전 양방향 인터랙티브 입력(로그인·OAuth 흐름 포함)
- main worker용 MCP 서버 — 21개 툴: `send_keys` / `send_key` / `broadcast` / `ctrl_c` / `read_panel` / `spawn_role` / `kill_panel` / `restart_panel` / `list_panels` / `list_hosts` / `queue_tasks` / `collect_workers` / `stop_watching` / `read_menu` / `select_option` / `wait` / `delegate` / `task_reply` / `task_cancel` / `task_get` / `task_list`
- 레이아웃 제어 — `Ctrl-A` 프리픽스 키맵, 4종 레이아웃 모드 순환, transcript 오버레이 + 스크롤백 페이저(§9.2)
- 세션 영속화 & resume — `session.json` 레코드, `caucus sessions` / `caucus resume`(§3.1)
- agent 백엔드 다중화 — `claude` / `codex`, role별 `model`·`agent_cli` override, main worker 자체 판단 지정
- Claude `Stop` hook → caucus 소켓 (턴 완료 라이브 신호)
- 라이브화된 워커 감시 진행
- 병렬 sub-agent worktree per agent
- AgentManifest (이벤트 소싱, 유지)
- 기본 role 8종 (`main` 오케스트레이터 + 기본 sub-agent `worker` + specialist 힌트 6종: architect / backend / reviewer / qa / scribe / serious-reviewer)
- 작업 분해·병합 정책: main worker 판단

### Non-goals (v1, v2 어디서도 안 만듦)
- **범용 멀티플렉서 경쟁.** caucus는 agent 팀 전용 — role·턴 경계·main worker 오케스트레이션을 안다. 사람이 직접 쓰는 일반 터미널 멀티플렉싱은 `tmux` / `zellij`가 그 자리를 차지하고 있다.
- **zellij 크레이트 통째 vendor / fork.** grid가 zellij 내부 ~140k LOC와 결합되어 깨끗한 추출이 불가능. caucus는 zellij가 서 있는 공개 크레이트(`vte`·`portable-pty`)를 직접 쓰고 zellij는 설계 레퍼런스로만 본다.
- **LLM judge 합의.** 결과 병합·판단은 main worker Claude가 자기 컨텍스트에서 직접 함. 별도 judge agent가 들어오면 가짜 자율성이 생기고 결과 추적이 흐려짐.
- **caucus 코어의 외부 API 호출.** Notion / kodex 등 외부 동기화는 main worker가 자기 MCP 툴박스로 처리. caucus 코어는 호출하지 않는다.
- **자체 swarm / agent marketplace.** 98개 agent / 자기학습 swarm 같은 표면은 의도적으로 안 만듦.

### caucus가 명시적으로 *아닌* 것
- **Claude Code의 대체가 아님.** agent 한 명을 위한 도구가 아니라 여러 agent를 팀으로 엮는 프레임.
- **범용 멀티플렉서(tmux / zellij)의 대체가 아님.** 일반 터미널 멀티플렉싱이 필요하면 그쪽을 그대로 씀.
- **dmux의 대체가 아님.** dmux의 "사람이 멀티 agent 병렬 운영" 모델이 필요하면 dmux 그대로 씀.


---

## 13. A2A — 패널 사이의 일 맡기기 (Agent2Agent v1.0)

패널끼리 일을 맡기고 진행 상태와 결과를 돌려받는 정본 경로는 A2A Task다(A2A v1.0.1 사양,
`specification/a2a.proto`). caucus가 Task 저장·상태 전이·전달의 단일 owner다(I-11). 패널의 화면이나
마지막 메시지는 Task 결과가 아니다 — 결과는 맡은 패널이 보고한 Artifact다. 키 입력(`send_keys`)은
깨우기 알림과 사람의 관찰·개입에 남는다.

### 13.1 데이터 모델 (caucus가 쓰는 A2A)

JSON은 ProtoJSON이다: camelCase 필드, enum은 proto 이름 문자열(`TASK_STATE_WORKING`), 타임스탬프는
UTC ISO 8601 밀리초(`2026-12-14T09:00:00.000Z`).

- **Task** `{id, contextId, status, artifacts?, history?}`. `id`·`contextId`는 caucus가 만든 UUID v4다
  (OS 난수 122비트 — 추측할 수 없다). 새 Task의 메시지에 `contextId`가 있으면 그대로 쓴다. `taskId`와
  그 Task의 것이 아닌 `contextId`를 함께 주면 거부한다(§3.4.3). `metadata`는 쓰지 않는다.
- **TaskStatus** `{state, message?, timestamp}`. `message`는 맡은 패널이 보고한 한 줄(질문, 실패
  이유, 진행 상황)이고 `role: ROLE_AGENT`다.
- **TaskState**. 열린 상태: `SUBMITTED`·`WORKING`·`INPUT_REQUIRED`·`AUTH_REQUIRED`. 끝난 상태:
  `COMPLETED`·`FAILED`·`CANCELED`·`REJECTED`. `UNSPECIFIED`는 쓰지 않는다.
- **Message** `{messageId, role, parts, taskId?, contextId?, referenceTaskIds?}`. 맡긴 쪽 메시지는
  `ROLE_USER`만 받는다. `history`에는 맡긴 쪽 메시지와 맡은 패널의 상태 메시지가 순서대로 남는다.
- **Part**. 메시지는 `text`, `data`(JSON 값), `url`을 받는다. 패널은 터미널이라 `raw` 바이트는 넣을
  수 없다(`content_type_not_supported`). Artifact의 Part는 `text`이고, 파일에서 왔으면 `filename`과
  `mediaType`이 붙는다.
- **Artifact** `{artifactId, name?, parts}`. `artifactId`는 caucus가 만든다.

### 13.2 상태 전이와 호출자

```
SUBMITTED ──► WORKING ⇄ INPUT_REQUIRED / AUTH_REQUIRED          (맡은 패널이 보고)
열린 상태 ──► COMPLETED / FAILED / REJECTED                     (맡은 패널이 보고)
INPUT_REQUIRED ──► WORKING                                      (맡긴 쪽·사용자의 답장)
열린 상태 ──► CANCELED                                          (맡긴 쪽·사용자)
열린 상태 ──► FAILED                                 (caucus: 맡은 패널이 kill되거나 되살지 못함)
```

| 주체 | 연산 | 결과 |
|---|---|---|
| 누구든 | 새 Task (`SendMessage`, `taskId` 없음) | SUBMITTED. 호출자가 맡긴 쪽(delegator)이 된다. 자기 자신에게는 못 맡긴다 |
| 맡은 패널 | `task_update` | 열린 상태에서 WORKING·INPUT_REQUIRED·AUTH_REQUIRED·COMPLETED·FAILED·REJECTED로. 같은 열린 상태를 다시 보고하면 진행 메시지다 |
| 맡긴 쪽·사용자 | 이어지는 메시지 (`SendMessage`, `taskId`) | INPUT_REQUIRED는 WORKING으로. 다른 열린 상태는 그대로 두고 메시지만 전달 |
| 맡긴 쪽·사용자 | `CancelTask` | CANCELED |
| caucus | 맡은 패널이 kill됨, restart·resume에서 되살지 못함 | FAILED, 상태 메시지 `caucus: <이유>` |

끝난 상태는 최종이고, 불법 전이는 API 모양이 막는다(I-11의 `Open`/`Closed`, `Report`).

AUTH_REQUIRED는 이어지는 메시지로 풀리지 않는다: 승인이 대화 밖에서 오는 상태이고, 맡은 패널(또는 그
도구 채널)이 WORKING을 보고해 푼다. 빔라인 게이트가 이것에 기댄다 — 승인 카드가 뜨면 그 패널로
`auth_required`("승인 대기")를 보고하고 카드가 닫히면 `working`을 보고하므로, 맡긴 쪽의 답장이 승인 전에
Task를 WORKING으로 돌리면 안 된다. 그 사이 Task는 정착 상태라 리마인더도 바쁨도 없다.

**호출자.** 제어 소켓에서 호출자는 주장이다 — 신호 소켓의 `CAUCUS_PANEL_ID`와 같은 신뢰 수준이고,
경계는 소켓에 닿을 수 있느냐다. 콜 줄의 `caller`(패널 id)가 있으면 그 패널, 없으면 사용자다.

**정착(settle).** 중단 상태(INPUT_REQUIRED·AUTH_REQUIRED)와 끝난 상태를 정착이라 한다 — 맡긴 쪽이
무언가 하거나 알아야 하는 상태로, blocking `SendMessage`가 돌아오는 상태(§3.2.2)와 같다.

### 13.3 저장

Task마다 `<session_root>/tasks/<task id>.json` 하나: A2A Task에 caucus 필드(`tenant` = 맡은 패널,
`tenantRole` = 만들 때 그 패널의 role — 패널이 사라진 뒤에도 보고가 그 이름으로 간다,
`delegator` = 패널 id 또는 `user`, 전달·리마인더 표시, 생성 번호 `createdSeq`)를 더한 것이다. 생성 번호는
store가 만든 앞선 모든 Task보다 하나 크다: ms 단위인 `created_at`과 무작위 id로는 같은 ms에 만든 두
Task의 순서를 가르지 못하므로, 지시·리마인더·보고는 이 번호로 순서를 정한다. 바꿀 때마다 임시 파일 +
rename으로 먼저 쓰고 성공한 뒤에만 메모리를 바꾼다 — 쓰기가 실패하면 그 호출은 `failed`로 답하고
상태는 그대로다. 예외는 이미 일어난 일의 표시(전달, 보고, 리마인더)다: 쓰기가 실패해도 메모리는 받아서
같은 프로세스에서 같은 envelope을 다시 치지 않고, 파일은 그 Task의 다음 쓰기에서 따라잡는다(그 전에
죽으면 한 번 더 갈 뿐이다). `caucus resume`은 이 디렉터리를 읽어 Task를 되살린다.

패널 id는 resume과 `restart_panel`에서 바뀐다. session record의 패널 항목에 이전 패널 id를 남기고,
resume은 패널을 다시 띄운 뒤 Task의 `tenant`·`delegator`를 새 id로 옮긴다. `restart_panel`도 같다.
새 패널이 이전 대화를 잇지 못하면(이을 대화 id가 없어 새 대화로 뜨면) 맡은 열린 Task의 지시를 하나도
보지 못한 것이므로, 전달·리마인더 기록을 0으로 돌려 지시를 다시 보낸다. 옮길 때 이전 패널에 타이핑
중이던 envelope은 버린다 — 그 send의 답은 이전 패널에 관한 것이라 새 패널의 Task에 표시하지 않고,
지시나 보고는 새 패널에 다시 간다.
kill된 패널, 에이전트가 스스로 끝나 `Exited`가 된 패널, 또는 restart·resume에서 다시 뜨지 못한 패널에
맡겨진 열린 Task는 FAILED가 된다 — 맡긴
쪽이 영원히 기다리지 않게. 그 패널이 맡긴 열린 Task는 caucus가 CANCELED로 닫고, 그 Task를 본 맡은
패널에는 취소 envelope(`from caucus`)이 간다. 그 패널에게 빚진 보고는 읽을 쪽이 없으므로 표시하고
끝낸다. 한 주인이 셋을 한다(`TaskStore::close_tasks_of`). 세션 종료(shutdown)는 Task를 그대로 둔다.
`Exited` 패널의 Task를 열어 두면 아무도 하지도 보고하지도 않는데 맡긴 쪽은 바쁜 채로 남아(리마인더가
멈추고 blocking 호출이 끝나지 않는다), `restart_panel`로 되살린 패널은 그 Task를 다시 받지 않는다 —
맡긴 쪽이 FAILED 보고를 받고 다시 맡긴다. resume은 로컬 패널을 모두 되살린 뒤,
열린 Task가 가리키는 패널 중 화면에도 없고 아직 돌아올 sub-host 패널도 아닌 것의 Task를 같은 주인으로
닫는다(`close_orphaned_tasks`). 재바인딩(resume, `restart_panel`, sub-host 복원)은 언제나 Task 파일을
먼저 쓰고 session record를 나중에 쓰므로, 그 사이에 caucus가 죽으면 Task는 새 id를, record는 옛 id를
가리킨다. 그래서 재바인딩은 Task를 옮기기 전에 `(옛 id, 새 id)`를 `tasks/rebinds`에 적고, session record가
쓰이면 그 기록을 지운다(`confirm_rebinds`). resume은 패널을 되살리기 전에 남은 기록을 새 것부터 거꾸로
보며, record가 새 id를 이미 적고 있지 않은 것만 Task를 옛 id로 되돌린다(`undo_unconfirmed_rebinds`) — 그
사이 새 id로 만들어진 Task까지. record는 썼는데 기록을 지우기 전에 죽었으면 record가 새 id를 적고 있으므로
건드리지 않는다. 그래서 Task는 record가 적은 id를 가리키고, 이어지는 resume이 거기서 다시 옮긴다. 기록은
다음 record 쓰기 때 지운다. 끊긴 resume을 다시 하면 Task를 되찾는다. 다만 `Exited` 패널은 그 id로 다시 돌지
않으므로(재시작은 Task가 옮겨 가는 새 패널이다) envelope을 보내지 않고 새 Task도 받지 않는다 —
화면에 없는 패널과 같다(`takes_envelopes`). 새 Task도, 열린 Task에 이어지는 메시지도
`invalid_request`("has exited", 화면에 없으면 "is not on screen")로 거부된다(`takes_work`) — 아무것도 닿지
않고, blocking 호출은 재시작이나 kill까지 기다리게 되므로.

### 13.4 바인딩: 제어 소켓 위의 A2A

custom binding이고 URI는 `urn:caucus:a2a:control-socket:v1`이다(§5.8). TCP는 열지 않는다. §9 JSON-RPC
바인딩(HTTP + SSE)이 아니라, 그 메서드 이름과 데이터 모델을 제어 소켓의 줄 단위 JSON(§10.3)에 올린
것이다: 연결당 콜 하나, reply 한 줄, 스트림 메서드는 reply 뒤에 이벤트 줄. 디코딩은 다른 제어 콜과 같은
`ControlRequest::from_control_call` 한 곳이다.

```
→ {"id":"g1","method":"SendMessage","caller":"<panel id>","serviceParams":{"A2A-Version":"1.0"},
   "params":{"tenant":"<맡을 panel id>",
             "message":{"messageId":"m-1","role":"ROLE_USER","parts":[{"text":"…"}]},
             "configuration":{"returnImmediately":true}}}
← {"id":"g1","result":{"type":"a2a","response":{"task":{"id":"…","contextId":"…",
     "status":{"state":"TASK_STATE_SUBMITTED","timestamp":"…"}}}}}
← {"id":"g1","error":{"code":"task_not_found","message":"…"}}
```

- `caller` — 호출 주체 패널 id, 없으면 사용자. A2A 메서드와 `task_update`만 읽는다.
- `serviceParams` — §3.2.6 서비스 파라미터, 키는 대소문자를 가리지 않는다. A2A 메서드에는
  `A2A-Version`이 필수이고 `1.0`만 받는다. 비어 있으면 0.3으로 읽어야 하므로(§3.6.2)
  `version_not_supported`다. 버전을 알아내는 `GetAgentCard`와 caucus 자체 콜 `task_update`는 받지
  않는다.
- `params` — 그 메서드의 A2A 요청 메시지 그대로. `tenant`는 대상 패널 id다.
- `result` — `{"type":"a2a","response":<그 메서드의 A2A 응답 메시지>}`.

| 메서드 | params → response | 동작 |
|---|---|---|
| `SendMessage` | `SendMessageRequest` → `SendMessageResponse` (`{"task":…}`) | `message.taskId`가 없으면 새 Task(`tenant` 필수, 호출 패널 자신이면 `unsupported_operation`), 있으면 이어지는 메시지. `returnImmediately`가 false(기본)면 Task가 정착할 때까지 reply를 붙잡는다. `historyLength` 적용 |
| `SendStreamingMessage` | 같은 요청 → 첫 줄 `StreamResponse{task}` | 이후 `SubscribeToTask`와 같은 스트림 |
| `GetTask` | `GetTaskRequest` → `Task` | `tenant`를 주면 맡은 패널과 같아야 한다 |
| `ListTasks` | `ListTasksRequest` → `ListTasksResponse` | `tenant` = 맡은 패널 필터, `contextId`·`status`·`statusTimestampAfter` 필터. 상태 시각 내림차순, `pageSize` 1–100(기본 50), 커서 `pageToken`(마지막 페이지면 `nextPageToken: ""`), `includeArtifacts` 기본 false(그때 `artifacts` 필드 없음) |
| `CancelTask` | `CancelTaskRequest` → `Task` | 맡긴 쪽·사용자만. 끝난 Task면 `task_not_cancelable` |
| `SubscribeToTask` | `SubscribeToTaskRequest` → 첫 줄 `StreamResponse{task}` | 이후 `{"id":…,"event":<StreamResponse>}` 줄(`statusUpdate`·`artifactUpdate`). 끝난 상태의 `statusUpdate` 뒤에 연결을 닫는다. 끝난 Task면 `unsupported_operation` |
| `GetAgentCard` | `{"tenant":…}` → `AgentCard` | 이 바인딩의 발견 방법(well-known URI 대신, §8.2). A2A 코어 메서드가 아니다. `tenant`이 이 세션의 패널이면 지금 일을 받지 못해도(종료, 보고할 수 없는 role) 카드를 준다 |
| `GetExtendedAgentCard` | | `unsupported_operation` (`extendedAgentCard: false`) |
| push 설정 4종 | | `push_notification_not_supported` |

스트림은 패널 이벤트와 같은 링(`EVENT_RING`)을 쓰고, 뒤처지면 `events_lost` 한 줄 뒤 닫힌다.

**맡은 패널의 보고 — `task_update` (A2A 밖).** A2A에는 서버 안의 에이전트가 자기 Task 상태를 쓰는
연산이 없다. caucus에서는 이것이 맡은 패널의 몫이다:

```
→ {"id":"u1","method":"task_update","caller":"<맡은 panel id>",
   "params":{"task":"<id>","state":"TASK_STATE_COMPLETED","text":"한 줄 상태",
             "artifacts":[{"name":"report.md",
               "parts":[{"text":"…","filename":"report.md","mediaType":"text/markdown"}]}]}}
← {"id":"u1","result":{"type":"a2a","response":<Task>}}
```

`state`는 WORKING·INPUT_REQUIRED·AUTH_REQUIRED·COMPLETED·FAILED·REJECTED 중 하나다. `caller`가 그
Task의 맡은 패널이 아니면 `permission_denied`. 패널의 도구 통로인 게이트가 그 패널 id로 보낸다.
`caucus task update`(13.7)는 같은 params(`a2a::store::ReportParams`)를 signal 소켓으로 보낸다. 둘 다
`ReportParams::decode` 하나로 풀고 `Multiplexer::report_task` 하나로 적용한다.

**오류 매핑** (§5.4):

| A2A 오류 | `error.code` |
|---|---|
| TaskNotFoundError | `task_not_found` |
| TaskNotCancelableError | `task_not_cancelable` |
| PushNotificationNotSupportedError | `push_notification_not_supported` |
| UnsupportedOperationError (끝난 Task에 메시지·구독, 확장 카드, 자기 패널에 위임, 보고할 수 없는 role에 위임) | `unsupported_operation` |
| ContentTypeNotSupportedError (`raw` part) | `content_type_not_supported` |
| VersionNotSupportedError | `version_not_supported` |
| 권한 오류 (맡은 패널이 아닌 보고, 맡긴 쪽·사용자가 아닌 취소·답장) | `permission_denied` |
| JSON-RPC -32600 / -32601 / -32602 (모르는 메서드, 잘못된 params, 없는 `tenant` 패널) | `invalid_request` |
| JSON-RPC -32603 (Task 파일 쓰기 실패) | `failed` |

InvalidAgentResponseError·ExtendedAgentCardNotConfiguredError·ExtensionSupportRequiredError는 caucus가
내지 않는다.

**자기 패널에 위임.** 새 Task의 `tenant`가 호출 패널(`caller`, main의 `delegate`면 main) 자신이면
UnsupportedOperationError(`unsupported_operation`)다 — 요청은 모양이 맞고 `tenant`도 살아 있는 패널이지만,
caucus가 지원하지 않는 "요청의 한 측면"(A2A §3.3.2)이다. 맡긴 쪽과 맡은 쪽이 같으면 보고가 자기에게
돌아오고 리마인더가 자기 위임을 재촉하므로, 그 일은 그 턴에 하거나 다른 패널에 맡긴다. 판정은 Task를
만드는 단 한 곳 `TaskStore::create`(`TaskError::SelfDelegation`)이고 거부는 아무것도 쓰지 않는다 —
blocking·streaming `SendMessage`와 `delegate`가 같은 답을 받는다. 사용자(`caller` 없음)는 패널이 아니므로
해당하지 않는다.

**보고할 수 없는 role에 위임.** `reports_via = "shell"` role의 `tools`가 Bash를 빼면 그 패널은 `caucus task
update`를 실행할 수 없어 Task를 영영 보고하지 못한다(plan mode나 `allowed_tools`는 Bash를 막지 못한다 —
모든 패널이 `--dangerously-skip-permissions`로 돈다). 그런 패널에 새 Task나 이어지는 메시지를 보내면
`unsupported_operation`이다(`takes_work`, `RoleSpec::can_report_tasks`). Task를 받지 않는 그런 role은 그대로
쓸 수 있으므로 로드 때 거부하지 않는다. Task를 맡기려면 role에 Bash를 주거나 `reports_via = "tool:<이름>"`을
쓴다.

### 13.5 Agent Card

패널마다 하나이고 `GetAgentCard {tenant}`로 읽는다:

```json
{"name":"worker-1","description":"worker: <role description>","version":"<caucus 버전>",
 "supportedInterfaces":[{"url":"unix:///tmp/caucus-…-ctl.sock",
   "protocolBinding":"urn:caucus:a2a:control-socket:v1","tenant":"<panel id>","protocolVersion":"1.0"}],
 "capabilities":{"streaming":true,"pushNotifications":false,"extendedAgentCard":false},
 "defaultInputModes":["text/plain","application/json"],"defaultOutputModes":["text/plain"],
 "skills":[{"id":"worker","name":"worker","description":"<role description>","tags":["worker"]}]}
```

`skills`는 roles.toml에서 그 역할의 `skills`(`[[roles.<r>.skills]]` — `id`·`name`·`description`·
`tags`·`examples`)이고, 없으면 역할 이름 하나짜리 기본 skill이다. 실행 중에 등록하는 API는 없다 —
skills는 역할 정의와 함께 roles.toml에 둔다.

### 13.6 이벤트 (`subscribe_events`)

Task가 바뀌면 그 순간 `subscribe_events` 피드에 한 줄이 나간다. 패널 행과 같은 `seq` 수열이지만, 행처럼
최신값으로 합치지 않고 변화마다 하나다:

```
← {"id":"s1","event":{"type":"task","seq":12,"tenant":"<맡은 panel>","by":"<panel id>|user|caucus",
    "update":{"task":{…}}}}                                              새 Task (history 포함)
← {…"update":{"message":{…}}}                                            이어지는 메시지
← {…"update":{"statusUpdate":{"taskId":"…","contextId":"…","status":{…}}}}
← {…"update":{"artifactUpdate":{"taskId":"…","contextId":"…","artifact":{…},"lastChunk":true}}}
```

`update`는 A2A `StreamResponse`이고 `by`는 그 변화를 일으킨 주체다(`caucus`는 kill·되살리기 실패 처리). 디스크에
쓰인 변화만 나간다. 구독 전 변화는 재생하지 않는다: 다시 붙는 구독자는 먼저 구독하고 그다음
`ListTasks{statusTimestampAfter}`로 놓친 Task를 읽는다.

리마인더(13.7)는 상태 전이가 아니므로 맡은 패널의 lane event `task_reminded {task, upto}`로 남는다
(`subscribe_lane_events`). `upto`는 caucus가 리마인더를 정한 때(턴이 끝난 때) 그 Task가 가진 지시의
수다: 리마인더는 처음 `upto`개의 지시에 대한 것이고, 리마인더가 타이핑을 기다리는 사이 온 지시는
들지 않는다. Task 기록은 다른 스트림(`subscribe_events`)으로 오므로, 구독자가 리마인더를 받은 뒤
`GetTask`로 지시를 세면 그 사이 온 지시까지 센다 — 리마인더 뒤에 지시가 왔는지는 `upto`로 판단한다.
0.14.2 전 caucus의 `task_reminded`에는 `upto`가 없다.

### 13.7 전달과 깨우기

**envelope.** 새 Task, 이어지는 메시지, 취소는 맡은 패널에 `[task <id> from <보낸 쪽 role | user>]
<text>`로 들어간다. text는 Part를 이어 붙인 것이다(`data`는 JSON, `url`은 `<url>`). 본문 안의
`[task `는 `\[task `로 바꾼다 — envelope 모양을 caucus 하나가 정하므로 escape도 caucus가 하고, 보내는
쪽은 escape하지 않는다. 보낸 쪽 이름과 본문의 제어 문자(C0 중 `\n`·`\t` 말고 전부, DEL, C1)와 서식
문자 전부(Unicode 일반 범주 Cf — U+200B–200F, U+202A–202E, U+2066–2069, U+FEFF, U+061C, U+2060–2064,
U+00AD, 태그 문자 U+E0001·U+E0020–E007F 등), 줄·문단 구분자(Zl·Zp, U+2028·U+2029)는 `\u{1b}`처럼
보이는 escape로 쓴다(`runtime::visible::visible`, Unicode 15.0 기준). 알려진 악용 문자 목록이 아니라
범주 하나로 정한다. 받는 쪽은 보낸 것을 보고, 그중 어느 것도 동작하지 않는다.
정착 보고도 envelope이라 같은 규칙을 타지만 머리가 다르다: `[task <id> report from <맡은 패널 role>]`.
Task를 받기도 하고 맡기기도 하는 패널(main, 위임하는 빔라인 패널)이 보고를 자기에게 온 일로 읽지 않게,
두 머리는 모양으로 갈린다. caucus가 main에 넣는 다른 글 — 워커 배달(push·pull·hook
reply 공용), question notice, broadcast 실패 notice, blocked-prompt notice, stranded nudge, resume notice — 도 조립하는 자리에서
같은 함수를 지난다. `[task ` escape도 그 함수(`visible`) 안에 있으므로, 워커의 마지막 메시지나 질문이
`[task … report from …]` 줄을 지어내도 main에는 `\[task `로 보인다. 읽는 쪽에게 같은 머리로 보이는
변형도 escape한다: `[` 뒤에 공백(탭·NBSP 포함)이 얼마든 오고 대소문자 상관없이 `task`가 오면 그 `[`를
`\[`로 쓴다. 보내기는 조건부 send(§10.3) `if_state=[idle, working]`다: chooser가 떠 있으면
거부되고 다음 tick에 다시 시도한다. 사용자가 `\r` 전에 그 줄을 가져가 제출되지 않은 지시
envelope(`Unsubmitted`)은 다시 치지 않는다 — 그 줄은 사용자 것이 되어 사용자가 직접 제출할 수 있으므로,
다시 치면 두 번 전달될 수 있다. 그것이 Task의 첫 지시면 caucus가 그 Task를 "the user took its
line; not delivered"로 실패시키고(`TaskStore::fail_undelivered`), 맡긴 패널은 그 실패 보고를
받는다. 이어지는 메시지면 Task는 그대로 두고 그 메시지를 전달된 것으로 넘기며, 맡긴 패널에만
전달되지 않았다고 알린다(`[task … from caucus]`). main에는 다른 caucus→main push처럼 `main_deliverable`(idle, 사람이
입력 중이 아님)일 때만 보낸다. 패널마다 한 번에 하나씩, 생긴 순서대로 보낸다. 지시(새 Task, 이어지는
메시지)와 정착 보고, 리마인더는 send가 쓰인 뒤에야 전달로 기록되고(Task 파일), 알림 큐(취소,
리마인더)는 메모리에만 있다 — 세션 재시작으로 잃은 취소는 Task 자체가 다시 말해 주고(닫힌 Task에 대한
보고는 거부된다), 잃은 리마인더는 기록되지 않았으므로 다음 Stop에 다시 간다. send가 쓰이지 않은 알림은
(거부든 오류든) 큐 맨 앞으로 돌아가 다시 간다. 알림은 패널이 envelope을
받을 수 없는 동안 기다리고, `restart_panel`·resume으로 Task가 새 id로 옮겨 가면 함께 옮겨 간다(타이핑
중이던 알림도). 새 대화로 뜬 패널에는 버린다 — 알림이 말하는 Task를 본 적이 없다. 영영 사라진 패널의
알림도 버린다(`close_tasks_of`). 한 패널에는 지시, 정착 보고,
알림 순으로 보낸다. 취소 알림은 맡은 패널이 그 Task를 받은 적이 있을 때만 간다.

지시와 알림(취소, 리마인더, 거부)은 패널 watch(§4)를 무장하지 않는다. 패널이 맡은 Task에 관한
것이고 그 결과는 Task로 돌아오므로, 같은 턴의 화면 텍스트까지 main에 배달하면 같은 일이 두 번, 다른
모양으로 보고된다. 정착 보고는 맡긴 패널 자신의 일을 잇는 턴을 연다: 그 패널이 정착하지 않은 Task를
맡고 있으면 결과가 그 Task로 돌아오므로 무장하지 않고, 아니면(키로 일을 받고 그중 일부를 위임한 패널)
보통의 일이므로 무장한다 — 그 패널의 최종 결과가 main에 닿게. 거꾸로, 키로 받은 일을 watch가 아직
지켜보는 패널에는 어떤 envelope(지시, 정착 보고, 알림)도 보내지 않고 그 일이 배달될 때까지 기다린다
(`envelope_ready`): 그 사이 들어간 envelope의 턴이 지켜보던 턴 안에서 열리면 그 결과가 watch 배달로도
main에 가서, Task의 일이 두 번 보고된다. 턴·`Working`·미결 프롬프트
회계(I-9)는 다른 프롬프트와 같다.

**계약.** 모든 패널의 시스템 프롬프트에 task contract(`role::prompt::task_contract`)가 붙는다: `[task …]`
메시지를 받으면 보고하고, 마지막 메시지는 결과가 아니다. main도 받는다 — 다른 sub-agent 계약은 받지 않지만
Task는 맡는다(빔라인 게이트의 뿌리 Task가 bl-main에 간다).
보고하는 길은 role의 `reports_via`(§6)가 정한다: `shell`이면 아래 명령, `tool:<name>`이면 그
도구(task id, 상태, 한 줄 text, Artifact). 리마인더 문구(`role::prompt::task_reminder`)도 같은
값을 따른다. ad-hoc role은 `worker` 프리셋의 값을 쓴다.

```
caucus task update <id> --state working|input-required|auth-required|completed|failed|rejected
    [--text <한 줄>] [--artifact <텍스트>]... [--artifact-file <경로>]...
```

이 명령은 `caucus signal note`와 같은 통로로 간다: `CAUCUS_SOCK`의 signal 소켓에 한 줄
`{"session_id","panel_id","ts","report":<task_update params>}`(`signal::TaskReportSignal`)을 쓴다. 서브호스트
패널의 `CAUCUS_SOCK`은 그 호스트 daemon의 소켓이고, daemon은 다른 신호처럼 번호를 붙여 main에 넘긴다 —
호스트가 어디든 보고 경로는 하나다. 신호처럼 그 패널이 도는 호스트를 거쳐 온 줄만 받는다. 이 신호와
명령이 없는 이전 caucus의 daemon은 보고를 조용히 버리므로, 링크 프로토콜 버전을 4로 올렸다
(`host::proto::PROTO_VERSION`) — 버전이 다른 호스트는 링크 때 거부되고 그 호스트의 caucus를 올려야 한다. 명령은 줄을
쓴 뒤 서버가 연결을 닫을 때까지(최대 2초) 기다린다. 서버는 줄을 큐에 넣은 뒤에야 닫으므로, 턴 안에서
쓴 보고는 그 턴의 Stop 신호보다 먼저 같은 큐에 있고 리마인더 판정이 그것을 본다. 판정 결과는 기다리지
않으므로 caucus는 거부된 보고를 그 패널에 `[task <id> from caucus] your report was refused: <이유>`
envelope으로 알린다. 명령이 직접 거부하는 것은 보고 자체가 틀린 경우뿐이다:
task id 꼴이 아님, 읽을 수 없거나 UTF-8이 아닌 파일, 1 MiB 넘는 줄. `--artifact-file`은 파일 내용을
UTF-8 text part로 담는다(`filename`, 확장자로 정한 `mediaType`).

**리마인더.** 패널의 턴이 Stop 신호로 진짜로 끝났을 때(미결 프롬프트 0, I-9) 그 패널에 맡겨져 envelope이 전달된
Task가 아직 SUBMITTED·WORKING이면 — 정착하는 보고 없이 턴을 끝낸 것이다 — 리마인더 envelope 하나를
보낸다. Task마다 지시(새 Task 또는 이어지는 메시지) 하나에 한 번뿐이다: 큐에 기다리는 동안 다시 넣지
않고, send가 쓰인 뒤에 Task 파일의 리마인더 표시와 `task_reminded`(그 지시 수 `upto`와 함께)를 기록한다.
리마인더의 글은 보낼 때 쓴다: 큐에서 기다리는 사이 Task가 정착했거나 다른 패널로 옮겨 갔으면 보내지
않고 버린다(`Notice::Reminder`) — 이미 닫힌 Task를 보고하라고 하지 않게.
자기가 맡긴 Task가 아직 정착하지 않은(SUBMITTED·WORKING) 패널은 그것을 기다리는 중이므로 리마인더를 받지 않는다(맡긴 Task가 입력·승인을 물으면 그쪽이 이 패널을 기다리는 것이므로 리마인더를 막지 않는다). caucus는 결과를
지어내지 않는다.

**맡긴 쪽에게.** 패널이 맡긴 Task가 정착 상태(§13.2)의 status를 새로 가질 때마다, 맡긴 패널은 그
status의 보고를 한 번 받는다. 빚은 저장된 Task에서 나온다: status는 설정될 때마다 번호(`status_seq`)를
하나씩 올리고, Task 파일의 `reported`가 지금 번호와 다르면 보고할 빚이 있다(`TaskStore::owed_reports`).
보고가 전해지면 `mark_reported(task, seq)`가 보낸 status의 번호를 적는다. 그 사이 status가 바뀌었으면 새
status가 다시 빚이 된다. 맡긴 쪽이 스스로 취소한 CANCELED는 빚이 아니다 — `cancel`이 그 번호를 바로
적는다. 사용자가 취소했으면 맡긴 패널에 보고한다. 시각(`status_at`)은 ms 단위라 한 ms 안의 두 status를 가르지 못하므로 쓰지 않는다. 별도의 watch나 메모리
큐가 없으므로 재시작해도 보고는 잃지도, 두 번 가지도 않는다. 보고는 envelope `[task <id> report from
<맡은 패널 role>] <상태>[: <상태 메시지>]`에 Artifact마다 1 KiB teaser(전체는 `task_get`)를 붙인 것이고 패널
화면이 아니다. 경로는 둘이다: envelope send(위 규칙, main에는 `main_deliverable`일 때)와 main의
`collect_workers` pull. pull은 main에게 빚진 보고를 전부 가져가며, 지금 타이핑 중인 하나는 건너뛴다.
main의 Stop hook 답(§7.6)은 보고를 싣지 않는다: hook의 block은 Claude Code가 "Stop hook reported a
problem"으로 보여 주므로, 보고는 main의 턴이 끝나 idle이 된 뒤 다른 맡긴 패널처럼 Task 메시지로
타이핑된다. 작업 중인 main에 들어가는 길이 hook뿐인 것도 아니다 — 보고는 그 턴이 끝나기를 기다리면 된다.
맡긴 패널 자신의 blocking `SendMessage`가 그 status로 답을 받았으면 그것이 보고다. 답(blocking 답, pull
답)에 실린 보고는 그 답 줄이 실제로 쓰였을 때만 표시된다 — 제어 서버가 `ControlJob::written`으로
알린다. 쓰였는지 모르는 동안에는 표시도 envelope도 없고 다른 답도 그 보고를 가져가지 않는다. 쓰이지 않았으면(읽는 쪽이 이미 끊김) 보고는 빚으로 남아 다음 경로로 간다. 사용자가 맡긴 Task는 이벤트로만 알린다. `collect_workers`는 아직 정착하지 않은, main이 맡긴
Task를 `task(s) still running`으로 함께 보여 준다. Task envelope이 열었거나 돌던 중에 들어간 턴을 도는
패널은 main을 stranded로 만들지 않는다(§7.6의 nudge 대상에서 빠진다): 그 일은 caucus가 준 것이다. 판정은
턴이 어디서 왔는지로 하고 Task의 지금 상태로 하지 않는다 — Task를 completed로 보고하고 턴이 끝날 때까지 몇
초 더 쓰는 패널은 그 턴을 마무리하는 중이다. `watch: false`인 send(§10.3)가 열거나 들어간 턴도 같다. 턴이
열리는 단 한 곳(`open_turn`)이 그것을 적는다(`unwatched_turns`).

**main의 MCP 도구.** `delegate(panel, text)`, `task_reply(task, text)`, `task_cancel(task)`,
`task_get(task)`, `task_list(state?, panel?)`. `decode_tool`이 각각을 A2A 호출(SendMessage, SendMessage
on task, CancelTask, GetTask, ListTasks)로 풀고(`ControlRequest::MainTask`), caucus가 `main_panel_id`를
caller로 실행한다 — 제어 소켓 A2A와 같은 경로다. 보내는 둘은 `returnImmediately: true`,
`historyLength: 0`이고, `task_list`는 history와 Artifact 없이 돌려준다. `task_list`의 `state`는
`input-required`처럼 쓴다(`TaskState::from_name`).

`register_round`는 이 트리에 없다 — `d81b888`이 라운드 도구를 패널 단위 watch로 바꿨다. 그 자리는 위
보고 규칙이 맡는다: 등록 없이 맡기는 순간 빚이 생길 수 있다. 기존 패널 watch는 그대로다.
