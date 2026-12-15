# claude-design-mcp

코딩 에이전트가 claude.ai의 **Claude Design**을 쓸 수 있게 해 주는 MCP 서버이자 명령줄 도구입니다(Rust).
프롬프트로 디자인을 만들고, 이어서 고치고, 파일을 읽거나 내려받고, 미리보기 이미지를 만들고,
디자인 시스템을 맞춰 둘 수 있습니다. API 키를 쓰지 않습니다. **내가 로그인한 Chrome 프로필**로
claude.ai 웹 화면을 Chrome DevTools Protocol로 조작하므로, 모든 디자인은 내 계정의 Claude Design이 만듭니다.

[English](README.md)

> [!WARNING]
> 비공식 도구입니다. claude.ai 웹 화면을 자동으로 조작하므로 claude.ai가 바뀌면 언제든 동작하지
> 않을 수 있습니다. 내 계정으로만 쓰고, 요금제 사용량과 하루 아티팩트 게시 한도(계정당 200회)를
> 지키고, 내 계정에 적용되는 약관에서 자동 사용이 허용되는지 직접 확인하세요.

**현재 상태:** 읽기 도구(목록, 파일, 상태, 기록, 진행 확인, 사용량, 내려받기, 미리보기)는 실제 claude.ai에서 확인했고, 쓰기 도구는 [docs/unofficial-api.md](docs/unofficial-api.md)에 정리한 API를 호출하며 단위 테스트로 검증했습니다. 2026-12-15에 실제 서비스에서도 확인했습니다(결과는 그 문서 4장).

## 동작 방식

- 계정마다 Chrome 프로필과 DevTools 포트를 따로 씁니다(`main` 9377, `sub` 9378, 추가 계정 9379부터).
  Chrome은 화면 없이 돌고, 같은 Chrome의 일반 사용자 에이전트를 씁니다. 20분 동안 쓰지 않으면
  스스로 닫히고 다음 호출 때 다시 켜집니다.
- 읽기(목록, 파일, 상태, 기록, 진행 확인, 내려받기)는 뒤에서 열린 claude.ai 페이지 안의 `fetch`로
  하므로 로그인 쿠키가 그대로 쓰이고, 보이는 탭을 건드리지 않습니다.
- 쓰기(생성, 이어 고치기, 파일 수정, 변형안, 디자인 시스템 동기화)도 같은 뒤쪽 페이지에서 claude.ai
  API를 부르며, 화면을 누르지 않습니다. 아티팩트를 만들고, 요청한 모델·노력 수준으로 Cowork 세션을
  열고, 디자인 시스템을 묶고, 첨부를 올리고, 세션에 프롬프트를 보낸 뒤 작업이 끝날 때까지 따라갑니다.
  작업 중 도구 권한 확인은 웹의 허용 버튼과 같은 방식으로 자동 승인하고
  (`CLAUDE_DESIGN_AUTO_APPROVE=0`이면 끔), Claude가 묻는 질문은 사람에게 남깁니다.

## 설치

Google Chrome(또는 `CLAUDE_DESIGN_CHROME`으로 지정한 Chromium 계열 브라우저)과 Rust 1.88 이상이 필요합니다.

```sh
cargo install --git https://github.com/llaaccop2/claude-design-mcp
```

## 처음 한 번 로그인

```sh
claude-design-mcp login
```

claude.ai가 열린 Chrome 창에서 로그인하면 창이 닫히고, 프로필은 `~/.cache/claude-design-mcp/chrome-profile`에
남습니다. 두 번째 계정은 `claude-design-mcp login --account sub`(또는 새 소문자 이름)로 추가합니다.

이미 실행 중인 브라우저의 계정도 DevTools WebSocket(예: CDP 중계기)으로 쓸 수 있습니다.

```sh
claude-design-mcp login --account work --ws 'ws://127.0.0.1:9333/devtools/browser/<id>?token={token}' --token-file ~/.relay-token
```

이 명령은 주소만 기록하고(`{token}`은 연결할 때마다 `--token-file`에서 읽으므로 토큰은 저장되지 않음)
로그인 상태를 한 번 확인하며, 창을 열지 않습니다. 서버는 그 브라우저를 켜거나 끄지 않고 기존 탭도
건드리지 않습니다. 직접 연 뒤쪽 페이지에서만 일하고, 쉬거나 끝날 때 그 페이지를 닫습니다.

## MCP 클라이언트에 연결

인자 없이 실행하면 stdio MCP 서버로 동작합니다.

```json
{
  "mcpServers": {
    "claude-design": {
      "command": "claude-design-mcp",
      "env": { "CLAUDE_DESIGN_CHROME": "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe" }
    }
  }
}
```

디자인 생성은 수십 분 걸릴 수 있으니 클라이언트의 도구 제한 시간을 끄거나 넉넉히 늘리세요.

## 도구

도구 21개와 명령줄 사용법, 설정 변수는 [영문 README](README.md#tools)에 정리되어 있습니다. 기본 모델은
Opus 5.5, 노력 수준은 엑스트라이며 호출마다 `model`, `effort`(`low`, `medium`, `high`, `extra`, `max`)로 바꿀 수 있습니다.
`design_iterate`도 `design_create`처럼 `attachments`(로컬 파일 경로 목록: 이미지, zip 등)를 받아 이어 보내는 프롬프트에
첨부합니다(명령줄은 `--attach`).
`design_history`는 Claude의 답변을 자르지 않고 돌려주며, `replyChars`를 주면 그 길이로 자릅니다.
`design_preview`는 보드가 선언한 크기(`$preview`)로 찍고, `fullPage: true`면 높이가 고정된 틀(예: 휴대폰 844px)을
내용 높이만큼 늘려 전체를 찍습니다.

## 디자인 검수

| 도구 | 하는 일 |
|---|---|
| `design_measure` | 보드 하나(디자인의 파일 또는 로컬 HTML 파일)를 그려 글자 크기×굵기, 글자 왼쪽 시작선, 숫자 오른쪽 끝, 44px보다 낮은 버튼·링크·입력, 모서리 반경, 글자·배경 색을 셉니다 |
| `design_annotate` | 발견 사항을 실제 요소 위에 빨간 네모와 번호로 표시하고, 파란 점선 기준선과 범례를 붙여 검수 그림 PNG 한 장으로 만듭니다. `postComments: true`면 각 발견을 같은 요소에 Claude Design 댓글로도 답니다 |
| `design_comments` | 디자인의 댓글 스레드를 보드, 위치, 해결 여부, 답글과 함께 보여 줍니다 |
| `design_comment` | `selector`, `text`, `point`로 고른 요소에 댓글을 고정하거나, `threadId`로 답글을 답니다 |
| `design_comment_resolve` | 댓글 스레드를 해결합니다(`resolved: false`는 다시 열기, `delete: true`는 삭제) |

보드는 디자인의 파일(`path`, `projectId` 또는 `name`과 함께)이나 로컬 HTML 파일(`file`, 예: 내려받은 `*.dc.html`)입니다.
로컬 파일은 그 폴더를 함께 내보내므로 `support.js`와 `ds/`가 그대로 불러와집니다. 크기는 보드가 선언한 `$preview`
크기를 쓰고, `width`/`height`로 바꿀 수 있습니다. 대상(`target`)은 `{selector}`(CSS 선택자), `{text}`(그 글자를 담은
가장 작은 요소), `{rect: {x, y, w, h}}`(보드 CSS 픽셀) 중 하나이고, `all: true`면 일치하는 요소를 모두 표시합니다.
찾지 못했거나 보드 밖에 있는 대상은 결과의 `unresolved`와 범례에 표시되며 조용히 빠지지 않습니다. 제목에 한글이
있으면 범례 머리말도 한국어로 나옵니다.

그릴 때는 휴대폰처럼 스크롤바를 숨깁니다. 캡처에 스크롤바가 나오지 않고, 스크롤되는 틀은 스크롤바 폭을 잃지 않고
보드 전체 폭으로 배치됩니다. 모든 단계에 시간 제한이 있어 멈춘 호출은 멈춘 단계를 적은 오류로 끝납니다. 보드 하나를
그리는 데 90초가 넘으면 `board Main: render timed out after 90s while waiting for network idle on Main.dc.html
(1 request in flight: https://…)`처럼, 호출 전체가 브라우저 세션·파일 읽기 여유에 보드당 90초를 더한 시간을 넘으면
`design_measure timed out after 270s while starting the browser session of account main`처럼 알립니다.
`design_preview`도 같은 방식으로 제한됩니다.

```sh
claude-design-mcp iterate <projectId> "첨부한 화면처럼 맞춰 줘" --attach ./shot.png --effort low
claude-design-mcp measure ./pull/Main.dc.html
claude-design-mcp annotate ./review.json --out ./review.png
claude-design-mcp comments <projectId>
```

Claude Design은 프롬프트가 열린 댓글을 처리하라고 하면 `read_comments` 도구로 댓글을 읽고 고칩니다. 예를 들어
`design_iterate { prompt: "Apply the open comments on this design and publish." }`처럼 보내면 됩니다. 이 서버가 단 댓글은
"Claude에게 보내기" 상태가 아니므로, Claude는 댓글 스레드에 직접 답글을 달지 못하고 대화 안에서 답합니다.

예전 Node.js판 `claude.design-mcp`와 같은 상태 폴더, 계정 목록, 아티팩트 색인, 기록 형식을 쓰므로
기존 설정과 로그인된 프로필을 그대로 이어받습니다.

## 라이선스

MIT
