param(
    [string] $BaseUrl = "http://127.0.0.1:8765",
    [string] $CollectorToken = "local-dev-token",
    [string] $OverlayToken = "local-overlay-token"
)

$ErrorActionPreference = "Stop"
$timestamp = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
$eventId = "native-smoke-$timestamp"

$health = Invoke-RestMethod -Uri "$BaseUrl/healthz"
$event = [ordered] @{
    schema_version    = "1.0"
    event_id          = $eventId
    message_type      = "platform.message.created"
    producer          = "csagent-smoke"
    producer_instance = "native-smoke"
    occurred_at       = "2026-11-15T08:00:00.000Z"
    sent_at           = "2026-11-15T08:00:00.000Z"
    sequence          = $timestamp
    idempotency_key   = $eventId
    payload           = [ordered] @{
        platform        = "taobao"
        shop_id         = "smoke-shop"
        account_id      = "smoke-operator"
        conversation_id = "smoke-conversation"
        actor           = @{ type = "customer"; id = "smoke-buyer" }
        message         = @{
            source_message_id = $eventId
            message_type      = "text"
            text              = "native smoke test"
        }
    }
}
$body = @{ batch_id = "smoke-$timestamp"; events = @($event) } | ConvertTo-Json -Depth 10
$headers = @{ "X-Collector-Token" = $CollectorToken }
$batch = Invoke-RestMethod -Method Post -Uri "$BaseUrl/v1/platform/events/batch" `
    -Headers $headers -ContentType "application/json" -Body $body
$sessions = Invoke-RestMethod -Uri "$BaseUrl/v1/sessions"
$pushes = Invoke-RestMethod -Uri "$BaseUrl/v1/overlay/pushes?since=0&token=$OverlayToken"

Write-Host "health: $($health | ConvertTo-Json -Compress)"
Write-Host "batch: accepted=$($batch.accepted.Count) duplicates=$($batch.duplicates.Count) rejected=$($batch.rejected.Count)"
Write-Host "sessions: $($sessions.total)"
Write-Host "pushes: $($pushes.items.Count)"
if ($batch.accepted.Count -lt 1 -or $sessions.total -lt 1) {
    throw "native smoke test failed"
}
