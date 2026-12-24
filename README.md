# flaresolverr-rust

Порт [flaresolverr-go](https://github.com/trinity-aml/flaresolverr-go) на Rust: прокси, который проводит
настоящий браузер через проверки Cloudflare и DDoS-Guard и говорит на API
[FlareSolverr](https://github.com/FlareSolverr/FlareSolverr).

Замена без изменений снаружи: те же endpoint'ы и поля, тот же `init.yaml`, те же переменные окружения и флаги
командной строки.

## Запуск

Нужен установленный Chrome/Chromium либо Firefox/[Camoufox](https://github.com/daijro/camoufox). Драйверы
скачиваются сами. На Linux без дисплея поставьте `Xvfb`: с ним браузер работает в обычном, а не в headless-режиме,
и проверки проходят заметно лучше.

```bash
cargo run --release
curl -sS -X POST http://127.0.0.1:8191/v1 \
  -H 'Content-Type: application/json' \
  --data '{"cmd":"request.get","url":"https://example.com","maxTimeout":60000}'
```

| адрес | что там |
| --- | --- |
| `/` | версия и user agent |
| `/health` | проверка, что сервис жив |
| `/v1` | API FlareSolverr |
| `/settings` | страница настроек |
| `/api/settings` | те же настройки в JSON |

Команды `/v1`: `request.get`, `request.post`, `sessions.create`, `sessions.list`, `sessions.destroy`. Поля запроса:
`url`, `session`, `session_ttl_minutes`, `maxTimeout`, `cookies`, `postData`, `proxy`, `returnOnlyCookies`,
`returnScreenshot`, `waitInSeconds`, `disableMedia`, `tabs_till_verify`.

## Браузеры

| `browser_backend` | чем управляется | браузер |
| --- | --- | --- |
| `chromedriver` (`chrome`, `chromium`) | пропатченный `chromedriver` | Chrome/Chromium |
| `geckodriver` (`firefox`, `camoufox`) | `geckodriver` | Firefox/Camoufox |
| `auto` | по имени файла в `browser_path`; если путь не задан — Chrome, а когда его нет — Firefox | |

Если `chromedriver` не нашёлся и не скачался, Chrome запускается напрямую через DevTools. Выбрать этот режим
явно нельзя.

Прокси с логином и паролем работают во всех трёх вариантах. При работе через прокси
WebRTC в обход него запрещён, иначе страница узнала бы настоящий IP. Для Firefox `disableMedia` в запросе не действует:
картинки отключаются только настройкой `disable_media`.

## Настройки

Каждый следующий источник важнее предыдущего: значения по умолчанию, `init.yaml` (из текущего каталога, а если там
его нет — рядом с программой), переменные окружения, флаги. Все ключи с пояснениями — в [init.yaml](init.yaml).
Файл с ошибкой не мешает запуску: он пропускается с предупреждением.

Переменные называются как ключи, только прописными буквами (`BROWSER_PATH`, `DRIVER_AUTO_DOWNLOAD`, …); для прокси —
`PROXY_URL`, `PROXY_USERNAME`, `PROXY_PASSWORD`. Без соответствия в `init.yaml`:

- `CHROME_ARGS`, `FIREFOX_ARGS` — дополнительные аргументы браузера;
- `FLARESOLVERR_TMPDIR` — где держать профили и логи драйверов (иначе `XDG_RUNTIME_DIR`, затем `/dev/shm`);
- `TMPDIR` — здесь сокет создаёт сам Chrome. Путь — не длиннее 62 байт, иначе Chrome не запустится
  (`Chrome instance exited`);
- `DISPLAY` — если задан, свой `Xvfb` не запускается;
- `LANG` — язык браузера.

Флаги: `-host`, `-port`, `-browser`, `-driver`, `-headless`, `-disable-media`, `-prometheus`, `-prometheus-port`,
`-version`.

Настройки, сохранённые на странице `/settings`, действуют сразу, кроме `host` и `port`; открытые сессии при этом
закрываются. В файле меняются только изменённые значения, комментарии остаются.

## Безопасность

У сервиса **нет аутентификации**, он рассчитан на доверенную сеть. `/settings` позволяет указать программу для
запуска, а `GET /api/settings` отдаёт пароль прокси открытым текстом. Не открывайте порт в интернет: слушайте
`127.0.0.1` или закройте доступ firewall'ом, reverse proxy или VPN. Запросы с чужих сайтов через браузер
отклоняются.

## Сборка

```bash
./build-all.sh                 # все платформы, результат в dist/
./build-all.sh linux-arm64     # одна
```

Нужны `cargo-zigbuild` и `zig`. Версия берётся из `VERSION`, из тега git или из `Cargo.toml`.

Релизы собирает GitHub Actions, когда отправлен тег с версией (`1.0.0`). Вручную: Actions → Release → Run workflow,
затем выбрать тег в списке «Use workflow from» или вписать его в поле. Повторный запуск заменяет файлы релиза.

## systemd

Unit [flaresolverr.service](flaresolverr.service) ждёт программу и `init.yaml` в `/opt/flaresolverr`:

```bash
sudo useradd --system --create-home --home-dir /var/lib/flaresolverr --shell /usr/sbin/nologin flaresolverr
sudo install -D dist/flaresolverr-linux-amd64 /opt/flaresolverr/flaresolverr
sudo install -m 644 init.yaml /opt/flaresolverr/
sudo install -m 644 flaresolverr.service /etc/systemd/system/
sudo systemctl enable --now flaresolverr
```

Чтобы страница `/settings` могла сохранять изменения, пользователю `flaresolverr` нужны права на запись в
`/opt/flaresolverr`.

## Лицензия

GPL-3.0, см. [LICENSE](LICENSE) и [NOTICE](NOTICE).
