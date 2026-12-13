# Proteus Modules

Реализации публичных контрактов [Proteus-core](https://github.com/Proteus-harness/Proteus-core).
Текущая версия первого согласованного набора — `0.1.0-alpha.3` (experimental).
Версии процессных контрактов учитываются отдельно. Совместимость между
alpha-выпусками не обещана; потребитель закрепляет конкретную ревизию.

Переход этой patch-серии на `workflow/v23` и typed Rust workflow helpers
согласован с companion patches Core. До публикации новой общей Core ревизии
Git pin в manifest остаётся прежним; отдельное применение только Modules
не является готовой сборкой. Для локальной проверки используйте helper
связывания из общего архива: он явно связывает patched Core и Modules через
локальные Cargo patches и обновляет lock в изолированной рабочей копии.
После публикации Core обновляются Git pin и lock. Core, Rust workflow workers
и необязательные Pi/OpenCode runtime устанавливаются вместе; старый
`workflow/v22` отклоняется при handshake.

Исходники сгруппированы по основному слоту:

| Каталог | Реализации |
|---|---|
| `model/` | Провайдеры моделей и авторизация |
| `workflow/` | Алгоритмы выполнения задач |
| `agent_coordination/` | [Порядок выполнения независимых задач](agent_coordination/small-batches/README.md) |
| `context/` | Построение контекста |
| `policy/` | Разрешения и подтверждения |
| `hook/` | Обработка истории, отбор инструментов |
| `tool/` | Файлы, shell, git, patch, plan, skills, Rust LSP, CodeMode, [чтение веб-страницы](tool/web-fetch/README.md) |
| `storage/` | [Чаты Conversation и журналы операций вне чата](storage/session-storage/README.md) |
| `context_provider/` | Поиск и память; некоторые также экспортируют tool |
| `components/` | Исполняемые сборки с несколькими exports |
| `research/` | Эксперименты вне основного Cargo workspace |

Размещение не выбирает реализацию в профиле и не даёт ей дополнительных прав.
Модуль с несколькими exports хранится один раз по основной ответственности;
каждый export имеет права своего контракта. Самостоятельные процессы и общий
тестовый fixture описаны в [reference.md](docs/reference.md).

## Каталог В Desktop

Источник каталога — этот Git-репозиторий:
`https://github.com/Proteus-harness/Proteus-modules.git`.
В корне находится [proteus-catalog.json](proteus-catalog.json) с независимыми
процессными пакетами, их версиями и объявленными exports. Версии, пути и
exports берутся из тех же manifests, что использует `package.py`.

Для установки индекс объявляет команду сборки выбранного пакета, например
`python3 package.py --package shell-tool`, и её ZIP-результат
`source.artifact` (`dist/shell-tool.zip`). Desktop получает весь workspace
на выбранной Git-ревизии, собирает выбранный пакет и устанавливает проверенный
ZIP. Одна папка `components/<id>-module` зависит от соседних библиотек и сама
по себе недостаточна. Для сборки нужны Rust, Git и Python 3.11+; для Linux x86_64
нужен также линкер LLD, выбранный в `.cargo/config.toml`. Чтение индекса само
по себе не запускает сборку. Отдельные готовые бинарники в этом индексе пока
не опубликованы.

После изменения package manifests обновите индекс без сборки:

```bash
python3 scripts/catalog.py --write
python3 scripts/catalog.py --check
python3 -m unittest discover -s tests -p 'test_catalog.py'
```

## Сборка И Проверка

Нужны Rust, Git, Python 3.11+ и LLD на Linux x86_64; для сборки CodeMode
также нужен C-компилятор. Gate Claude command hooks дополнительно требует
Node.js 22.19+ и npm. Проверка установки Pi/OpenCode в полном gate готовит
их закреплённые npm-зависимости через `npm ci`; сам CodeMode работает без Node.js.
Контракты и test harness подключены по фиксированному Git commit в Cargo.toml;
соседний checkout harness для обычной сборки не требуется.

```bash
python3 package.py --package plan-tool
python3 package.py --package plan-tool --install /path/to/Proteus
cargo build --locked # только самостоятельные пакеты; без Core/Desktop
python3 scripts/test.py full
python3 scripts/test.py -p rg-search --lib
```

Runner получает путь к harness из Cargo metadata: интеграционные тесты читают
его fixtures и профили из той же ревизии, против которой собраны зависимости.
Полный gate и scope `-p proteus-reference-module` включают Node-тесты
Claude command hooks. Runner задаёт `PROTEUS_HOOK_SDK_ROOT`
из той же закреплённой зависимости Core, поэтому SDK integration tests
не пропускаются из-за отсутствия переменной окружения. Никакие модели
с платным API не вызываются.
`research/tool-output-artifacts` собирается отдельным `--manifest-path`.

GitHub Actions запускает этот gate только вручную. Обычные push и PR не
запускают проверки. Общая релизная сборка запускается тегом `v*` в
Proteus-desktop и использует закреплённую ревизию Modules.

Каждая поставляемая группа реализаций имеет свой `components/<id>-module` и бинарник
`proteus-<id>-module`. `package.py --package <id>` собирает только этот пакет
и зависимости и создаёт `dist/<id>.zip`. `--install /path/to/Proteus` заменяет
только его бинарник и metadata в существующей поставке; Core, Desktop и другие
пакеты не собираются. Перезапустите backend после обновления: hot reload не
добавлялся. Изменение общего SDK/runtime требует пересборки его потребителей.

Пакет `code-mode` добавляет инструмент `code_mode`: модель пишет JavaScript,
вызывает существующие tools через `await tools.call(name, args)` и возвращает
короткий итог через `text()`. Установка:
`python3 package.py --package code-mode --install /path/to/Proteus`.
Подключение остаётся явным; текущие профили не меняются автоматически.
API, ограничения исполнения и пример — в [CodeMode](docs/reference.md#codemode).

`package.py --bundle /path/to/runtime` готовит весь набор. `--no-build` использует
пути последней успешной сборки из `dist/.artifacts/<profile>.json` без Cargo:
проверяет SHA-256 бинарника, version и exports, но не свежесть исходников.
Индекс без SHA-256 требует новой сборки выбранного пакета. Пути берутся из Cargo artifacts, включая
внешние target/cache каталоги. Общий `proteus-reference-module` остался только
для conformance/differential tests и не входит в обычную поставку.

Версию комплекта для релиза Desktop задаёт `workspace.metadata.proteus.release-version`
в корневом `Cargo.toml`. У каждого пакета своя `package.version`: её используют
каталог и установщик. При выпуске комплекта выравнивать версии пакетов не нужно.

Установщик сначала готовит бинарник, licenses и metadata, затем заменяет файлы.
При перехваченной ошибке возвращает прежние файлы; если восстановление не удалось,
сообщает путь к сохранённой копии. Это не транзакция при аварии процесса и не
блокировка одновременных установщиков. SHA-256 в metadata относится к фактически
установленной staged-копии; смена артефакта после build/reuse останавливает публикацию.

Авторизация ChatGPT выполняется через поставляемый пакет моделей:
`proteus-model-pack-module auth openai_codex login`.
Состояние локального входа: `proteus-model-pack-module auth openai_codex status`.
Без явного `auth_file` используется
`~/.config/Proteus-harness/secrets/chatgpt.json`; CLI принимает свой путь через
`--auth-file`.

Native OpenCode model export устанавливается отдельно от Rust-пакетов:
`python3 workflow/opencode-runtime/install.py --prefix /absolute/ready/Proteus`.
Он использует pinned SDK OpenCode для каталога и model transport и читает
существующий API key из OpenCode v2; Pi для этого пути не нужен. Выбор этого
model export не включает workflow, tools, context или compactor OpenCode.
Каталог моделей и точные effort variants поступают автоматически через
`model.catalog.v1`, без списка aliases в конфиге. Авторизация, пример подключения,
ограничения и Node-тесты — в [OpenCode Native Adapters](workflow/opencode-runtime/README.md).

На Linux/glibc каждый worker до запуска потоков ограничивает malloc
двумя аренами, чтобы уменьшить удержание свободной памяти при множестве
компонентов. Явные `MALLOC_ARENA_MAX` и `GLIBC_TUNABLES` с
`glibc.malloc.arena_max` имеют приоритет; process-host environment policy
при этом не меняется.
Он использует тот же process protocol, что и любой внешний модуль. Модули
не зависят от приложения и его расширений. Конфигурация slots и примеры:
[документация harness](https://github.com/Proteus-harness/Proteus-core/blob/main/docs/architecture/modules.md).

## Отложенные Эксперименты И Происхождение

Из [PR #79](https://github.com/Qweasd123tg/proteus-modules-dot/pull/79),
ревизия `450238e59688980180b22154706e1543f24c84df`, перенесено извлечение owned
Responses `response/output` и восстановленных streamed items через move.
Это убирает глубокие копии JSON при завершении ответа OpenAI-адаптера;
borrowed fallback, порядок, metadata и usage сохраняют прежнее поведение.
Уменьшение постоянного RSS/PSS этим изменением не измерялось.

[research/dcp](research/dcp/README.md) — отложенный эксперимент с отдельным
Node executable и hook/tool exports. Он исключён из штатных профилей,
поставки и общего test gate; npm запускается только вручную в его каталоге.
Библиотечные реализации линкуются в отдельные процессные пакеты. Общая обвязка
`components/module-runtime` не зависит от implementations; отдельного native ABI нет.
Код DCP и его upstream имеют лицензию AGPL-3.0-or-later; сведения и notices
сохранены в его каталоге. Лицензии остальных заимствованных частей находятся
рядом с исходниками.

[hook/claude-command-hooks](hook/claude-command-hooks/README.md) — отдельный
Node entry для явно выбранного `strict_subset` Claude command hooks
(PreToolUse/Stop). Он использует закреплённый публичный hook-process SDK Core,
сохраняет scripts и command strings, предоставляет инспекцию без исполнения
и не входит в Rust reference executable. Это ограниченный путь переноса,
не полная совместимость с чужим harness. Node-тесты входят в общий gate;
отдельный запуск описан в README адаптера.

История implementations перенесена из `Proteus-agent` (ныне Proteus-core),
авторы и коммиты сохранены. После выделения исходники размещены по слотам.

Внешний Ptyxis сохраняет полный вывод во временные capture-файлы на диске до завершения/закрытия. Preview читает только ограниченные head/tail; этот режим не предоставляет дисковую квоту. Для неограниченного вывода используйте обычный exec/source_capture с его квотой.
