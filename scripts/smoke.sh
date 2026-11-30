#!/usr/bin/env bash
# 冒烟：环境 CRUD + hosts 注入 + 实例生命周期 + Agent API 端点 + 登录态（launch/capture/reset/409/克隆）
# 前置：应用已运行（Agent API on 127.0.0.1:17890）
# 可选环境变量 HOSTS_SOURCE：返回 hosts 格式文本的 http(s) URL；未提供时跳过 hosts 注入相关断言
set -euo pipefail

HOSTS_SOURCE="${HOSTS_SOURCE:-}"

BASE="http://127.0.0.1:17890/api/v1"
PASS=0; FAIL=0

ok()   { PASS=$((PASS+1)); echo "  ✓ $1"; }
bad()  { FAIL=$((FAIL+1)); echo "  ✗ $1"; }
check(){ if [ "$1" = "$2" ]; then ok "$3"; else bad "$3（期望 $2 实际 $1）"; fi }
jqpy() { python3 -c "import sys,json;d=json.load(sys.stdin);print($1)"; }

command -v python3 >/dev/null || { echo "需要 python3"; exit 1; }
curl -s --max-time 3 "$BASE/environments" >/dev/null || { echo "Agent API 未就绪 ($BASE)"; exit 1; }

echo "[0/10] 内核状态 + MCP"
KS=$(curl -s "$BASE/kernel/status" | jqpy "d['version'] if d.get('found') else ''")
[ -n "$KS" ] && ok "kernel/status: 系统 Chrome ${KS}（$(curl -s "$BASE/kernel/status" | jqpy "d['source']")）" || bad "kernel/status 未找到 Chrome"
# MCP over Streamable HTTP：initialize 握手（响应为 SSE 帧，提取 data 行）
MCP_NAME=$(curl -s -X POST http://127.0.0.1:17890/mcp -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}' | python3 -c "
import sys, json
for line in sys.stdin.read().splitlines():
    if line.startswith('data:'):
        data = line[5:].strip()
        if data:
            print(json.loads(data)['result']['serverInfo']['name'])
            break
")
check "$MCP_NAME" "chrome-host" "MCP initialize 握手"

echo "[1/10] 创建环境"
if [ -n "$HOSTS_SOURCE" ]; then
  ENV=$(curl -s -X POST "$BASE/environments" -H 'content-type: application/json' \
    -d "{\"name\":\"smoke-$(date +%s)\",\"hostsSourceUrl\":\"$HOSTS_SOURCE\"}")
else
  ENV=$(curl -s -X POST "$BASE/environments" -H 'content-type: application/json' \
    -d "{\"name\":\"smoke-$(date +%s)\"}")
fi
ENV_ID=$(echo "$ENV" | jqpy "d['id']")
[ -n "$ENV_ID" ] && ok "环境已创建 $ENV_ID" || bad "环境创建失败: $ENV"

echo "[2/10] PATCH 环境（改名 + 清空 hosts 源 + 再设置）"
PATCHED=$(curl -s -X PATCH "$BASE/environments/$ENV_ID" -H 'content-type: application/json' \
  -d '{"name":"smoke-renamed","hostsSourceUrl":null}')
NAME=$(echo "$PATCHED" | jqpy "d['name']")
check "$NAME" "smoke-renamed" "PATCH 改名生效"
HS=$(echo "$PATCHED" | jqpy "d['hostsSourceUrl']")
check "$HS" "None" "PATCH 置空 hostsSourceUrl"
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X PATCH "$BASE/environments/$ENV_ID" -H 'content-type: application/json' \
  -d '{"hostsSourceUrl":"notaurl"}')
check "$CODE" "400" "非法 hostsSourceUrl → 400 HOSTS_SOURCE_INVALID"
if [ -n "$HOSTS_SOURCE" ]; then
curl -s -X PATCH "$BASE/environments/$ENV_ID" -H 'content-type: application/json' \
  -d "{\"hostsSourceUrl\":\"$HOSTS_SOURCE\"}" > /dev/null
fi

echo "[2.5/10] Extensions"
EXT_DIR="${TMPDIR:-/tmp}/smoke-ext-$(date +%s)"
mkdir -p "${EXT_DIR}"
printf '{"name":"Smoke Marker","version":"0.1.0","manifest_version":3}' > "${EXT_DIR}/manifest.json"
EXT=$(curl -s -X POST "$BASE/extensions" -H 'content-type: application/json' -d "{\"path\":\"${EXT_DIR}\"}")
EXT_ID=$(echo "$EXT" | jqpy "d['id']")
[ -n "${EXT_ID}" ] && ok "注册用户扩展（manifest 元数据提取）" || bad "扩展注册失败: ${EXT}"
NSYS=$(curl -s "$BASE/extensions" | jqpy "len([e for e in d if e['type']=='system'])")
check "$NSYS" "1" "内置 system 扩展种子（environment-label；net-rules/page-diagnostics 已于 0.8.0 退役）"

# 按任意路径注册非法目录应 400（服务端校验 manifest）
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X POST "$BASE/extensions" -H 'content-type: application/json' -d '{"path":"/nonexistent/ext-dir"}')
check "$CODE" "400" "非法路径注册 → 400"
# 同目录重复注册 → 409 EXTENSION_ALREADY_EXISTS（I 域契约，exit 4 的服务端来源）
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X POST "$BASE/extensions" -H 'content-type: application/json' -d "{\"path\":\"${EXT_DIR}\"}")
check "$CODE" "409" "同目录重复注册 → 409"
# 清理注册项（不清理会在列表里累积为 invalid：临时目录随运行结束被删）
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X DELETE "$BASE/extensions/$EXT_ID")
check "$CODE" "200" "移除冒烟扩展注册（不残留）"
rm -rf "${EXT_DIR}"

echo "[3/10] 创建 Instance（hosts 现拉注入）"
INS=$(curl -s --max-time 900 -X POST "$BASE/environments/$ENV_ID/instances")
INS_ID=$(echo "$INS" | jqpy "d.get('id','')")
HR=$(echo "$INS" | jqpy "len(json.loads(d['hostRules'])) if d.get('hostRules') else 0")
[ -n "$INS_ID" ] && ok "Instance 已创建 $INS_ID" || bad "Instance 创建失败: $INS"
if [ -n "$HOSTS_SOURCE" ]; then
  [ "$HR" -gt 0 ] && ok "hosts 快照已落库（$HR 条映射）" || bad "hostRules 快照为空"
else
  check "$HR" "0" "未配置 hosts 源 → 无注入"
fi

echo "[4/10] 状态/cdp/focus"
STATUS=$(curl -s "$BASE/instances/$INS_ID/status" | jqpy "d['status']")
check "$STATUS" "running" "实例运行中"
WS=$(curl -s "$BASE/instances/$INS_ID/cdp" | jqpy "1 if d.get('webSocketUrl') else 0")
check "$WS" "1" "CDP endpoint 含 webSocketUrl"
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X POST "$BASE/instances/$INS_ID/focus")
check "$CODE" "200" "focus 唤出"

echo "[4.5/10] Tab API + navigate"
NTAB=$(curl -s -X POST "$BASE/instances/$INS_ID/tabs" -H 'content-type: application/json' -d '{"url":"https://example.com"}')
NTID=$(echo "$NTAB" | jqpy "d['id']")
[ -n "$NTID" ] && ok "POST tabs 新建标签页" || bad "POST tabs 失败: $NTAB"
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X POST "$BASE/instances/$INS_ID/tabs" -H 'content-type: application/json' -d '{"url":"notaurl"}')
check "$CODE" "400" "非法 URL → 400"
curl -s -X POST "$BASE/instances/$INS_ID/navigate" -H 'content-type: application/json' -d "{\"tabId\":\"$NTID\",\"url\":\"https://example.org\"}" > /dev/null
CODE=$(curl -s -o /dev/null -w "%{http_code}" "$BASE/instances/$INS_ID/tabs")
check "$CODE" "200" "GET tabs 可用"
# 0.8.0：正式版 Chrome 已移除 --load-extension，扩展经 CDP Extensions.loadUnpacked 加载——
# 断言启动开关在、且 Activity 无 extension-load-failed
LOAD=$(ps -p $(curl -s "$BASE/instances/$INS_ID" | jqpy "d['pid']") -o command= | grep -c "enable-unsafe-extension-debugging" || true)
check "$LOAD" "1" "实例带扩展调试开关（loadUnpacked 前置）"
EXTFAIL=$(curl -s "$BASE/environments/$ENV_ID/activity?limit=200" | jqpy "len([e for e in d if e.get('event')=='extension-load-failed' and e.get('targetId')=='$INS_ID'])")
check "$EXTFAIL" "0" "扩展加载无失败（Activity 无 extension-load-failed）"
PPORT=$(curl -s "$BASE/instances/$INS_ID" | jqpy "d.get('proxyPort')")
[ -n "$PPORT" ] && [ "$PPORT" != "None" ] && ok "实例有代理端口 proxyPort=$PPORT" || bad "proxyPort 缺失"

echo "[5/10] 环境运行时摘要"
SUMMARY=$(curl -s "$BASE/environments/$ENV_ID/status" | jqpy "d['instances']['running']")
check "$SUMMARY" "1" "env status: 1 running"

echo "[6/10] restart（stop+start，hosts 重拉）"
STATUS=$(curl -s --max-time 120 -X POST "$BASE/instances/$INS_ID/restart" | jqpy "d['status']")
check "$STATUS" "running" "restart 后仍 running"

echo "[7/10] 重复 start 应 409"
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X POST "$BASE/instances/$INS_ID/start")
check "$CODE" "409" "409 INSTANCE_ALREADY_RUNNING"

echo "[8/10] stop-all（环境级）"
STOPPED=$(curl -s -X POST "$BASE/environments/$ENV_ID/stop-all" | jqpy "len(d['stopped'])")
check "$STOPPED" "1" "stop-all 停止 1 个实例"
STATUS=$(curl -s "$BASE/instances/$INS_ID/status" | jqpy "d['status']")
check "$STATUS" "stopped" "实例已停止"

echo "[8.5/10] Settings + Activity"
D0=$(curl -s "$BASE/settings" | jqpy "1 if d['developerMode'] else 0")
curl -s -X PUT "$BASE/settings" -H 'content-type: application/json' -d '{"developerMode":true}' > /dev/null
D1=$(curl -s "$BASE/settings" | jqpy "1 if d['developerMode'] else 0")
curl -s -X PUT "$BASE/settings" -H 'content-type: application/json' -d '{"developerMode":false}' > /dev/null
D_FLIP=$((1 - D0))
curl -s -X PUT "$BASE/settings" -H 'content-type: application/json' -d "{\"developerMode\": $([ "$D0" = "1" ] && echo false || echo true)}" > /dev/null
D2=$(curl -s "$BASE/settings" | jqpy "1 if d['developerMode'] else 0")
[ "$D2" = "$D_FLIP" ] && ok "Developer Mode 开关持久化（${D0}→${D2}）" || bad "Developer Mode 开关异常（${D0}→${D2}）"
curl -s -X PUT "$BASE/settings" -H 'content-type: application/json' -d "{\"developerMode\": $([ "$D0" = "1" ] && echo true || echo false)}" > /dev/null
curl -s -X PATCH "$BASE/environments/$ENV_ID" -H 'content-type: application/json' -d '{"keepAlive":true}' > /dev/null
KA=$(curl -s "$BASE/environments/$ENV_ID" | jqpy "1 if d['keepAlive'] else 0")
check "$KA" "1" "PATCH keepAlive 生效"
ACT=$(curl -s "$BASE/environments/$ENV_ID/activity?limit=10" | jqpy "len(d)")
[ "$ACT" -ge 1 ] && ok "Activity 流有事件（$ACT 条）" || bad "Activity 流为空"

echo "[9/10] Login Profile：惰性建行 → 空母本 capture → 409 → capture --from 空实例 → 409 → reset"
LP=$(curl -s "$BASE/environments/$ENV_ID/login-profile")
ST=$(echo "$LP" | jqpy "d['status']")
check "$ST" "not_configured" "login-profile 惰性建行"
# 空母本不再被标成 ready v1（此前会永久阻塞 first-login）：传统 capture → 409 SESSION_CAPTURE_FAILED
LP=$(curl -s --max-time 30 -X POST "$BASE/environments/$ENV_ID/login-profile/capture")
CODE=$(echo "$LP" | jqpy "d.get('error',{}).get('code')")
check "$CODE" "SESSION_CAPTURE_FAILED" "capture 空母本 → 409 SESSION_CAPTURE_FAILED（不再假 ready）"
LP=$(curl -s "$BASE/environments/$ENV_ID/login-profile")
ST=$(echo "$LP" | jqpy "d['status']")
check "$ST" "not_configured" "被拒后状态不变（仍 not_configured）"
# 从已停止但未登录的实例捕获：导出 Cookie 为空 → 同码拒绝
LP=$(curl -s --max-time 30 -X POST "$BASE/environments/$ENV_ID/login-profile/capture" -H 'content-type: application/json' \
  -d "{\"fromInstanceId\":\"$INS_ID\"}")
CODE=$(echo "$LP" | jqpy "d.get('error',{}).get('code')")
check "$CODE" "SESSION_CAPTURE_FAILED" "capture --from 空实例（无 Cookie）→ 409"
LP=$(curl -s -X POST "$BASE/environments/$ENV_ID/login-profile/reset")
ST=$(echo "$LP" | jqpy "d['status']")
V=$(echo "$LP" | jqpy "d['snapshotVersion']")
check "$ST,$V" "not_configured,0" "reset 归零回 not_configured"
# 母本 launch 登录浏览器子系统已于 0.3.0 移除（AGENT-API「登录态」章，breaking）——
# 现行契约：实例即登录源（实例登录→关闭→自动保存→create 克隆），capture/reset 见上

echo "[10/10] start（已停止实例重启）+ 克隆判定（not_configured → 不克隆）+ 删除"
STATUS=$(curl -s --max-time 120 -X POST "$BASE/instances/$INS_ID/start" | jqpy "d['status']")
check "$STATUS" "running" "start 重启成功"
curl -s -X POST "$BASE/instances/$INS_ID/stop" > /dev/null
INS2=$(curl -s --max-time 120 -X POST "$BASE/environments/$ENV_ID/instances")
INS2_ID=$(echo "$INS2" | jqpy "d.get('id','')")
LPID=$(echo "$INS2" | jqpy "d.get('loginProfileId','')")
# 第 9 段已 reset 回 not_configured：clone_for_instance 对非 Ready 母本返回 None（不克隆），
# 新实例 loginProfileId 必为 null（「ready 后克隆」的正向断言需真实 Cookie 母本，交给 evals 真机 case）
[ "$LPID" = "None" ] && ok "reset 后新建实例不克隆登录态（loginProfileId=null，与 not_configured 一致）" || bad "not_configured 环境的新实例不应带 loginProfileId，实际=${LPID}"
curl -s -X POST "$BASE/instances/$INS2_ID/stop" > /dev/null
curl -s -X DELETE "$BASE/instances/$INS2_ID" > /dev/null
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X DELETE "$BASE/instances/$INS_ID")
check "$CODE" "200" "实例已删除"
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X DELETE "$BASE/environments/$ENV_ID")
check "$CODE" "200" "环境已删除（含 login profile 级联）"

# ── [10.5] CDP 会话代理（v0.2+ 远程接入数据面；本地即可验证）─────────────
# 可选环境变量 REMOTE_TOKEN：设置时额外经 17891 鉴权监听器验证 Bearer 三态
echo "[10.5/10] CDP 会话代理（sessions + /cdp 白名单 + 负路径）"
RA_ENV=$(curl -s -X POST "$BASE/environments" -H 'content-type: application/json' -d '{"name":"smoke-cdp-proxy"}' | jqpy "d['id']")
RA_INS=$(curl -s --max-time 120 -X POST "$BASE/environments/$RA_ENV/instances" | jqpy "d['id']")
SID=$(curl -s -X POST "$BASE/instances/$RA_INS/cdp/sessions" | jqpy "d['sessionId']")
SEXP=$(curl -s -X POST "$BASE/instances/$RA_INS/cdp/sessions" | jqpy "d['expiresAt'] > 0")
check "$SEXP" "True" "会话发放（expiresAt 有效）"
# 代理路径不走 /api/v1 前缀，直连 17890 根路径
WSURL=$(curl -s "http://127.0.0.1:17890/cdp/$RA_INS/$SID/json/version" | jqpy "d['webSocketDebuggerUrl'].startswith('ws://127.0.0.1:17890/cdp/')")
check "$WSURL" "True" "代理 /json/version 且 WS URL 已改写"
CODE=$(curl -s -o /dev/null -w "%{http_code}" "http://127.0.0.1:17890/cdp/$RA_INS/00000000-0000-0000-0000-000000000000/json/list")
check "$CODE" "404" "伪造会话 → 404 SESSION_NOT_FOUND"
CODE=$(curl -s -o /dev/null -w "%{http_code}" "http://127.0.0.1:17890/cdp/$RA_INS/$SID/json/new")
check "$CODE" "400" "变更类端点不代理 → 400"
curl -s -X POST "$BASE/instances/$RA_INS/stop" > /dev/null
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X POST "$BASE/instances/$RA_INS/cdp/sessions")
check "$CODE" "409" "实例停止后发放 → 409"
CODE=$(curl -s -o /dev/null -w "%{http_code}" -X DELETE "$BASE/environments/$RA_ENV")
check "$CODE" "200" "代理冒烟环境已删除（实例级联）——资源已清理"

if [ -n "${REMOTE_TOKEN:-}" ]; then
  echo "[10.6/10] 17891 鉴权监听器（REMOTE_TOKEN 已提供）"
  CODE=$(curl -s -o /dev/null -w "%{http_code}" "http://127.0.0.1:17891/api/v1/settings")
  check "$CODE" "401" "无 token → 401"
  CODE=$(curl -s -o /dev/null -w "%{http_code}" -H "Authorization: Bearer $REMOTE_TOKEN" "http://127.0.0.1:17891/api/v1/settings")
  check "$CODE" "200" "正确 token → 200"
  CODE=$(curl -s -o /dev/null -w "%{http_code}" -H "Authorization: Bearer wrong" "http://127.0.0.1:17891/api/v1/settings")
  check "$CODE" "401" "错误 token → 401"
  # 17891 已就绪（上面 200 已证）→ 隧道状态的 landingReady 必为 true（监听器与隧道状态联动，防脱节）
  LR=$(curl -s -H "Authorization: Bearer $REMOTE_TOKEN" "http://127.0.0.1:17891/api/v1/remote-access/status" | jqpy "d['landingReady']")
  check "$LR" "True" "remote-access/status landingReady == true（17891 就绪）"
else
  echo "[10.6/10] 跳过（可选：REMOTE_TOKEN=<令牌> 时验证 17891 三态）"
fi

echo
echo "结果: PASS=$PASS FAIL=$FAIL"
[ "$FAIL" = "0" ]
