# dm

Claude Code와 Codex가 같은 컴퓨터에서 서로 질문하고, 한쪽에서 하던 작업을 다른 쪽에서 이어가는 CLI다. 두 에이전트 모두 `dm` 스킬 하나를 쓴다. Orca와 `dm run`으로 실행한 프로그램도 메시지를 주고받을 수 있다.

## 설치

macOS 또는 Linux에서 Claude Code와 Codex에 `dm` 스킬을 설치한다.

```sh
npx skills add rekyungmin/dm --skill dm --agent codex claude-code -g
```

스킬은 첫 사용 때 로컬 `dm`을 찾는다. CLI가 필요하면 이 저장소의 [GitHub 릴리스](https://github.com/rekyungmin/dm/releases)에서 운영체제와 CPU에 맞는 바이너리를 내려받고 SHA-256을 확인한 뒤 `~/.local/bin/dm`에 설치한다. 이때 Claude Code와 Codex의 세션 시작 훅도 등록한다. Codex가 훅 신뢰를 요청하면 `/hooks`에서 승인한다.

터미널에서 `dm`을 쓰려면 `~/.local/bin`을 `PATH`에 추가한다. 소스에서 빌드해 바로 설치하려면 Rust가 있는 환경에서 저장소 루트의 `./scripts/install.sh`를 실행한다.

## 질문하고 답하기

같은 저장소에서 두 세션을 열고 **“Claude 리뷰 세션에 테스트가 통과했는지 물어봐”**라고 요청한다. CLI에서는 `dm list`에 나온 이름이나 주소로 질문한다.

```sh
dm list
dm ask 리뷰 '테스트 통과했어?' --wait 2m
```

dm은 질문을 우편함에 저장하고 연결된 상대 세션에 알린다. 미답변 질문이 하나면 상대는 `dm reply '응, 통과했어.'`로 답한다. 대기 시간이 지나도 보낸 쪽은 같은 질문 ID로 `dm wait`를 실행해 답을 받을 수 있다.

수신 세션에서 `dm reply` 실행이 허용돼 있으면 Claude Code와 Codex 모두 첫 사용자 입력 전에도 질문에 회신할 수 있다. `dm status <질문-ID>`로 답이 우편함에 기록됐는지 확인한다.

## 작업 이어받기

받는 쪽을 원래 작업 폴더에서 열고 **“Claude에서 하던 작업을 여기서 이어받아”**라고 요청한다. 직접 명령을 쓸 때는 현재 열려 있는 창에 맞춰 한 줄만 입력한다.

| 입력 위치 | Claude → Codex | Codex → Claude |
|---|---|---|
| 작업 중인 에이전트 입력창 | `! dm switch codex` | `! dm switch claude` |
| 원래 세션이 닫힌 뒤 일반 터미널 | `dm switch codex` | `dm switch claude` |
| 원래 작업 폴더에서 연 받는 쪽 입력창 | `! dm resume` | `! dm resume` |

작업 중인 창은 세션 ID를 자동으로 확인한다. 일반 터미널에서는 제목과 마지막 요청을 보고 대화를 고른다. `dm switch`가 출력한 명령으로 대상 세션을 열거나, 안내된 기존 창에서 계속한다. 새 워크트리에서 Claude가 폴더 신뢰를 요청하면 승인 후 같은 명령을 다시 실행한다.

받는 세션은 원래 모델을 다시 호출하지 않고 로컬에 남은 대화와 도구 결과를 읽는다. 최근 기록은 최대 128개 항목, 합계 64 KiB까지 전달된다. 같은 워크트리를 사용하므로 스테이징한 변경, 미커밋 수정, 미추적 파일도 그대로 이어간다. 세션 재개나 문맥 압축 뒤에는 시작 훅이 인계 기록과 미답변 질문을 다시 여는 명령을 알려 준다.

토큰 한도에 따른 자동 전환·복귀와 팀 조율 권한 승계는 설계 단계다.

## 보관과 정리

`dm storage`로 용량을 확인하고 `dm cleanup --dry-run`으로 정리 대상을 미리 본다. `dm cleanup`은 완료 후 30일이 지난 메시지 본문과 수신 확인 후 30일이 지난 인계 본문을 즉시 정리한다. 완료 후 90일이 지난 메시지 기록은 후속 대화에 필요한 경우에만 보관한다. 미답변 질문과 미수신 인계도 보관한다.

전체 명령은 `dm --help`에서 확인할 수 있다. [명령별 사용 예](skills/dm/SKILL.md)
