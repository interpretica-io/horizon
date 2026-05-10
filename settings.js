{
  "listen": "127.0.0.1:8080",
  "database_url": "postgres://horizon:horizon@127.0.0.1:5432/horizon",
  "logs_dir": "./logs",
  "api_token": "supersecret",
  "executor": {
    "max_concurrent": 4
  },
  "hooks": [
    {
      "type": "plain",
      "name": "demo-plain",
      "path": "/hooks/demo",
      "secret": "change-me",
      "signature_header": "X-Hub-Signature-256",
      "command": ["sh", "-c", "cat > /tmp/last-payload.json && echo received"],
      "timeout_secs": 30,
      "on_status": {
        "command": ["sh", "-c", "echo \"$(date -u +%FT%TZ) run=$HORIZON_RUN_ID status=$HORIZON_STATUS exit=$HORIZON_EXIT_CODE\" >> /tmp/horizon-status.log"],
        "timeout_secs": 10
      }
    },
    {
      "type": "github_app",
      "name": "horizon-ci",
      "path": "/gh/horizon-ci",
      "app_id": 123456,
      "private_key_path": "./secrets/horizon-ci.pem",
      "webhook_secret": "change-me-too",
      "check_name": "horizon",
      "command": [
        "sh", "-c",
        "git clone --depth=1 https://x-access-token:$HORIZON_GH_TOKEN@github.com/$HORIZON_REPO.git work && cd work && git fetch --depth=1 origin $HORIZON_HEAD_SHA && git checkout $HORIZON_HEAD_SHA && make ci"
      ],
      "command_timeout_secs": 1800,
      "on_status": {
        "command": ["sh", "-c", "curl -s -X POST $SLACK_WEBHOOK -d \"{\\\"text\\\":\\\"$HORIZON_REPO@$HORIZON_HEAD_SHA → $HORIZON_STATUS\\\"}\""],
        "timeout_secs": 15
      }
    }
  ]
}
