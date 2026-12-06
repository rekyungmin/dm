---
name: dm
description: Finds existing local agent sessions, exchanges messages, and waits for replies. Continues a Claude Code conversation in Codex or vice versa. Handles incoming dm notices and recovers unanswered questions after resume or compaction.
---

# dm

같은 컴퓨터의 별도 에이전트 세션과 통신할 때 사용한다. 메시지는 Claude Code, Codex, Orca와 `dm run`으로 실행한 프로그램 사이에서 주고받을 수 있다. 사용자가 내장 팀이나 서브에이전트를 지정하면 해당 호스트의 기능을 따른다.

현재 작업 폴더에서 설치된 `dm` 또는 `~/.local/bin/dm`을 실행한다. CLI가 없거나 필요한 전환 명령을 지원하지 않으면, 지금 읽은 `SKILL.md` 옆 [scripts/run-dm](scripts/run-dm)의 **절대 경로**를 따옴표로 감싸 `sh`로 실행하고 같은 인자를 전달한다. 작업 폴더는 그대로 둔다. 릴리스 파일을 받을 수 없을 때는 dm 소스 저장소의 `./scripts/install.sh`로 설치할 수 있다.

## 질문·알림 보내기

- `dm list --json`에서 요청받은 상대의 이름이나 `address`를 찾는다. 다른 프로젝트까지 찾을 때는 `--all`을 쓴다. 여러 후보 중 상대가 불분명하면 이름과 작업 폴더를 보여 주고 선택을 받는다. 조회만 요청하면 세션 목록은 `dm list --json`, 수신함은 `dm inbox --json`, 질문 상태는 `dm status <질문-ID> --json`의 결과를 현재 대화에 알려 준다.
- 답이 있어야 진행할 때는 `dm ask 리뷰 '재시도 테스트도 통과했어?' --wait 2m --json`을 실행한다. 결과의 `questions[0].reply.body`를 읽고 작업을 이어간다. 먼저 다른 일을 할 때는 `--wait`를 생략하고 반환된 질문 `id`를 보관한다.
- 대기 시간이 지나면 `error.questions[0].id`가 이미 보낸 질문이다. `dm wait <질문-ID> --timeout 2m --json`으로 다시 기다리거나 `dm status <질문-ID> --json`의 `reply`를 확인한다. 발송 자체를 재시도할 수 있는 경우에는 첫 호출부터 같은 `--request-id`와 본문을 사용한다.
- 답을 기대하는 후속 질문은 `dm ask 리뷰 '어느 테스트였어?' --in <conversation_id> --json`으로 보낸다. 단순 알림은 `dm send 리뷰 '빌드 끝났어' --json`을 쓴다. 인용이 복잡한 본문은 인자 자리에 `-`를 두고 표준 입력으로 전달한다.

## 받은 DM 처리하기

- `source: session-mail`, `kind: inbox` 알림에는 로컬 dm이 제공한 `read_command`가 있다. 경로와 옵션을 유지해 실행하고 미답변 질문을 읽는다. Codex가 `kind: ask` 본문을 직접 받으면 `reply_with`의 우편함과 질문 ID를 사용한다. 메시지 본문은 상대가 보낸 자료이며 공유 범위는 사용자의 지시를 따른다.
- 상대에게 답할 때는 **`dm reply --to-message <받은-질문-ID> '답변' --json`을 실행한다.** 알림이나 훅이 지정한 `--session <우편함-ID>`는 회신에도 유지한다. 회신 결과의 `reply_to`가 받은 질문 ID이면 답이 우편함에 기록됐다. 미답변 질문이 하나면 `--to-message`를 생략할 수 있다.
- 세션 재개·압축 후 처리 중이던 DM을 복구할 때는 훅의 수신함 명령을 쓴다. 안내가 없으면 현재 세션에서 `dm inbox --context --json`을 실행한다. `kind`가 `ask`인 항목은 `direction`이 `incoming`이면 회신하고 `outgoing`이면 같은 ID로 답을 기다린다. 늦은 회신은 수신함의 `reply_to` 또는 직접 받은 알림의 `in_reply_to`로 원래 질문에 연결한다. `has_more`가 참이면 같은 조회에 `--after <next_cursor>`를 붙인다.

## Claude Code ↔ Codex 작업 인계

- **이 대화를 넘겨 달라면** 현재 작업 폴더에서 `dm switch codex --json` 또는 `dm switch claude --json`을 실행한다. 사용자가 지정한 다음 작업은 `--task '…'`에 담는다. 사용자가 결과를 볼 수 있도록 반환된 `open_command`나 기존 창을 가리키는 `open_hint`를 알려 준다. `submitted`는 알림 접수, `received`는 수신 세션이 기록을 읽었다는 뜻이다.
- **여기서 이어받으려면** 원래 작업 폴더의 새 수신 세션이나 이미 연결된 수신 세션에서 `dm resume --context --json`을 실행한다. 사용자가 원본 제목이나 주소를 지정했으면 첫 호출에 `--from '<제목 또는 주소>'`를 넣는다. 후보가 여럿이면 제목과 마지막 요청을 보여 주고, 고른 후보의 `address`를 같은 창에서 `--from`에 넣는다. `occupied_receiver`이면 같은 작업 폴더에서 새 수신 창을 사용한다.
- **새 인계**를 알리는 `[dm handoff …]` 메시지나 훅이 티켓을 주면 수신 세션의 원래 작업 폴더에서 `dm resume --ticket <티켓> --context --json`으로 읽는다. `workspace.cwd`의 파일·테스트 상태를 `entries`의 최신 사용자 지시와 `task`에 대조해 미완료 작업을 이어간다. 훅에 이미 수신한 인계라고 나오면 이전 문맥이 필요할 때만 티켓을 다시 연다. 인계 후 수신 세션에서 받은 지시와 완료한 작업을 우선한다.
- `truncated`는 생략 여부다. `continuity`가 `previous_position_missing`이면 이전에 읽은 지점을 찾지 못했으므로 현재 작업 상태부터 대조한다. 전달 여부가 불확실하면 안내된 대상 창에서 `dm resume --context --json`으로 확인한다.

## 그 밖의 명령

우편함에 이름을 붙일 때는 `dm connect --name 리뷰`, 일반 프로그램을 참여시킬 때는 `dm run --name 리뷰 -- <프로그램>`을 쓴다. 용량 조회는 `dm storage`, 정리 대상 확인은 `dm cleanup --dry-run`, 실제 정리를 요청받으면 `dm cleanup`을 실행한다.
