# Происхождение OpenAI Codex Subscription Adapter

`openai_codex` — provider implementation для ChatGPT OAuth и подписочного
Responses endpoint. Это адаптация сетевого пути, а не копия всего runtime
Codex или OpenCode.

## Каталог OpenAI и совместимых серверов

При запросе каталога `openai` и `openai_compatible` отправляют
`GET <base_url>/models`. Укажите тот же префикс API, что и для чата.
Например, при `base_url = "https://host/gateway/v1/"` модуль запросит
`/gateway/v1/models`, а чат использует `/gateway/v1/responses`.

Для стороннего сервера укажите `api_key`, `api_key_file` (по умолчанию поле
`openai_api_key` в JSON) или `api_key_env`. Без явного источника ключа
запрос каталога уйдёт без авторизации. Автоматически подставлять
`OPENAI_API_KEY` для каталога можно только на стандартном адресе OpenAI.
Настройки авторизации чата остаются прежними.

Минимальный ответ сервера — `{"data":[{"id":"vendor/model"}]}`.
В списке сохраняется порядок сервера и первое вхождение каждого непустого
ID. Для подписи используется `display_name`, затем `name` или сам ID.
Список не меняет возможности профиля и не ограничивает ручной выбор
модели. Ответы HTTP 204, 404, 405 и 501 означают, что каталога нет.

При `supports_reasoning_config = true` селектор читает уровни из
`supported_reasoning_levels`, `reasoning_efforts` или `supported_reasoning_efforts`.
Элемент списка может быть строкой или объектом с полем `effort`.
Значение `default_reasoning_level` или `default_reasoning_effort` должно входить
в список. Если шлюз отдаёт только ID, задайте `reasoning_efforts` в
`[models.<имя>]` для нужной пары провайдера и модели.

Для Sub2API включите `codex_gateway = true` в секции провайдера
`openai_compatible` с поддержкой рассуждений. Proteus запрашивает
`GET /models?format=codex`, только если хотя бы у одной модели основной
список не содержит ни одного из трёх полей уровней или все они равны
`null`. Дополняются только такие модели и только по точному совпадению ID.
Явно заданный пустой список не заменяется данными из второго ответа.
Если второй запрос не удался, основной список останется доступен.
В этом режиме `ultra` и `persistent` кодируются как для OpenAI Responses.

## Продолжение чата

На стандартных адресах OpenAI и ChatGPT потоковые запросы с идентификаторами
сессии и ветки используют [WebSocket Responses](https://developers.openai.com/api/docs/guides/websocket-mode).
Для совместимого шлюза включите `responses_websocket = true` в секции провайдера.
Значение `false` оставляет HTTP. При отказе подключения модуль переходит на HTTP.
После обрыва активного потока, ошибки отправки или тайм-аута модуль возвращает
ошибку без повтора уже отправленного запроса. Следующие вызовы этого клиента
в течение пяти минут идут через HTTP, включая разрешённые сценарием повторы
после сохранения прогресса. При повторном закрытии WebSocket с кодом 1013
(Try Again Later) интервал до следующей попытки WebSocket растёт: 5, 10, 20,
40 и далее 60 минут. Это не задерживает HTTP-запросы. Успешный ответ через
WebSocket сбрасывает интервал.

По достижении 55 минут с открытия соединения следующий запрос идёт по новому
WebSocket. Активный ответ не прерывается. Если сервер уже сообщил о часовом
лимите, адаптер отдаёт `StreamDisconnected` без пятиминутного перехода на HTTP.
Решение о повторе принимает сценарий после сохранения завершённых вызовов.

Первый запрос передаёт всю видимую историю. Пока соединение открыто, модуль
сверяет параметры и историю с отпечатком прошлого запроса и ответа. При
совпадении он передаёт `previous_response_id` и новые элементы. Хранение
ответов у провайдера остаётся выключенным (`store = false`). При изменении
истории или параметров полный запрос уходит заново. Если первое событие
сообщает `previous_response_not_found`, модуль один раз передаёт полную
историю. При обрыве после отправки транспорт возвращает ошибку.

Новый `turn_id` передаётся с каждым ходом и сам по себе не сбрасывает
продолжение. Смена сессии, ветки или авторизации открывает новое соединение.
Модуль держит одно свободное соединение до пяти минут и отвечает на Ping.
После 15 секунд простоя он проверяет связь перед отправкой.

`working_context` оставляет перед первым запросом пользователя постоянный
заголовок с лимитом окна. Счётчики остаются в `$PROTEUS_CONTEXT/meter.json`.
Если лимит неизвестен, `windowTokens` равен `null`; модуль не подставляет
лимит другой модели. [Напоминания о размере и повторах](../../docs/reference.md#рабочий-контекст-proteus)
и предупреждение об отклонённой правке идут в конце запроса.

Заметки — данные, а не инструкции. Когда текст меняется, новая версия
заменяет старую после последнего доступного цельного блока. Без такого
блока заметки следуют за заголовком. Новые вызовы и изменение только списка
исключений не передвигают заметку, пока её блок остаётся в истории.
Сокращение не правит журнал: префикс до первого изменения пригоден для
повторного использования, но фактическое попадание в кэш определяет сервер.

Для подтверждения окончания `exec_command` нужен выход с тем же
`exec_generation` и номером сессии. Один номер недостаточен. Если Core
пометил UUID привязки как недоступный, сам запуск можно убрать без
предположений о его результате. Это не разблокирует опросы `write_stdin`. Для `spawn_agent` нужен итоговый отчёт `wait_agent`
для того же пути, роли и поколения. Завершение только разрешает выбрать блок
для исключения. Ввод `write_stdin` и текст задания субагенту из аргументов
в архив не копируются.

Профили `simple` и `repo_aware` передают задачу источникам контекста,
а в запросе модели текст задачи уже есть в сообщении пользователя.

## Уровни и режимы рассуждения OpenAI

В профиле и истории сохраняется выбор пользователя. `ultra` и `persistent`
обрабатываются при сборке запроса. Обычные уровни, в том числе `max`,
и настройка `reasoning.summary` передаются без подмены. Другие серверы
с совместимым API продолжают получать исходные значения.

### Подписка ChatGPT

Доступные пункты меню определяет каталог конкретной модели. Преобразование
опирается на [реализацию Codex](https://github.com/openai/codex/blob/4a0dc511098c2890dc31eedc744a61a3845dc4bc/codex-rs/protocol/src/openai_models/reasoning_effort.rs#L11-L38).

- `persistent` отправляет `reasoning.effort = "disabled"` и локальную инструкцию
  разработчика `<persistent_mode>` для продолжения и проверки работы в пределах
  задания. Такое сочетание [проверяет Codex](https://github.com/openai/codex/blob/4a0dc511098c2890dc31eedc744a61a3845dc4bc/codex-rs/core/tests/suite/remote_models.rs#L641-L753).
  Proteus не импортирует удалённые инструкции каталога и не запускает таймер
  или дополнительный цикл после завершения задачи.
- Для `ultra` используется доступный `multi_agent_reasoning_effort`, затем
  `max`, затем последний уровень в порядке каталога. При выборе исключаются
  оба локальных режима, чтобы не отправить их как уровень. Если подходящего
  уровня или модели в каталоге нет, используется `medium`.
  Клиент использует общий с меню пятиминутный кэш `/models` данного
  подключения. Ошибка обновления останавливает отправку задачи.
  Транспортный повтор использует те же сериализованные байты.

### Публичный Responses API

Для настроенного подключения `openai` с `supports_reasoning_config = true`
на `https://api.openai.com/v1` можно добавить в профиль такой пресет.

```toml
[providers.astra]
provider = "openai"
model = "gpt-6.3-astra"
stream = true
reasoning_efforts = ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"]

[providers.astra.reasoning]
effort = "high"
summary = true
```

Для [Persistent на Astra](https://developers.openai.com/api/docs/guides/persistent-reasoning)
адаптер убирает `reasoning.effort`, устанавливает
`reasoning.experimental.persistent.deadline = "24h"` и добавляет инструмент
`clock`. При `store = false` история сохраняет `reasoning_deadline`,
`current_time_reminder`, `clock_call` и `clock_call_output` в порядке ответа.
Повторная отправка этих элементов сохраняет срок при продолжении работы.
Автоматического продления нет. Для других моделей адаптер возвращает ошибку
до отправки запроса с `persistent`.

В режиме `ultra` Astra получает [уровень `max`](https://developers.openai.com/api/docs/models/gpt-6.3-astra).
У других моделей публичного API уровень выбирает сам сервер. Для обоих
подключений OpenAI при доступном `spawn_agent` адаптер добавляет к запросу
краткую локальную инструкцию `<multi_agent_mode>` по образцу
[режима Codex](https://github.com/openai/codex/blob/4a0dc511098c2890dc31eedc744a61a3845dc4bc/codex-rs/core/src/session/multi_agents.rs#L111-L140).
Она предлагает делегировать независимую работу. Права инструментов, доступные
роли и лимиты параллелизма по-прежнему задаёт профиль Proteus.

## Серверное Сжатие Контекста

Typed model operation `Compact` использует V2-путь Codex на
`67cc3c318dc8b5532db6ade4182b1dc6f3870889`:
[collector](https://github.com/openai/codex/blob/67cc3c318dc8b5532db6ade4182b1dc6f3870889/codex-rs/core/src/compact_remote_v2.rs)
и [trigger request](https://github.com/openai/codex/blob/67cc3c318dc8b5532db6ade4182b1dc6f3870889/codex-rs/core/src/compact_remote_v2_attempt.rs).
Обычный Responses запрос сохраняет историю, instructions, tools и controls;
адаптер снимает output schema и добавляет последним `compaction_trigger`.
Это также описано в [официальной документации OpenAI](https://developers.openai.com/api/docs/guides/compaction#request-compaction-with-an-explicit-trigger).

- `supports_compaction` включён по умолчанию у ChatGPT OAuth и стандартного
  `https://api.openai.com/v1`. Для другого Responses сервера требуется явное
  `capabilities.supports_compaction = true`; OpenAI-совместимость сама по себе
  не подтверждает поддержку encrypted checkpoint. Явное `false` отключает её.
- `Compact` всегда использует SSE независимо от настройки обычной генерации.
  Успех требует `response.completed` и ровно одного завершённого compaction
  item. HTTP 200, один `output_item.done` без terminal либо копия checkpoint
  только в финальном output array недостаточны. Промежуточный checkpoint не
  публикуется как завершённое сообщение.
- Содержимое хранится как conversation `Opaque` с форматом
  `openai.responses.compaction.v1`. Сохраняется точный provider item, включая
  ciphertext и optional id; он повторно кодируется в исходном месте input.
  Только upstream alias `compaction_summary` при чтении нормализуется в
  `compaction`, как при serde roundtrip нативного Codex.
  Это не поддержка произвольных provider item ids или `store=true`.
- При повторном `Compact` прежний checkpoint входит в его input. Encoder
  проверяет discriminator и non-empty `encrypted_content` и отклоняет чужие
  opaque formats, а также отправку checkpoint серверу без этой capability.
  Ciphertext не превращается в обычный текст. Совместимость между разными
  аккаунтами/моделями этим не гарантируется.
- Ошибка или обрыв не переключает запрос в diagnostic non-stream fallback.
  Обычные OAuth refresh и transport retries сохраняются; выбор локальной
  стратегии и bounded remote retries принадлежат preparation hook.

Сохранение пользовательских anchors и durable history replacement выполняет
hook/workflow через общий model contract. Адаптер не вызывает их напрямую и
не читает credentials других приложений.

Для encrypted checkpoint доступна отдельная локальная операция
`model.input_estimate.v1`. Формула взята из
[history.rs:656–674,699–712](https://github.com/openai/codex/blob/67cc3c318dc8b5532db6ade4182b1dc6f3870889/codex-rs/core/src/context_manager/history.rs#L656)
на том же pin: UTF-8 длина `encrypted_content` умножается с насыщением на 3,
делится на 4, затем с насыщением вычитается 650; результат округляется вверх
при делении на 4 и ограничивается canonical `u32`. Base64 не декодируется,
обёртка, id и status не учитываются; нулевой результат остаётся нулём.
Операция работает и для ранее сохранённого `openai.responses.compaction.v1`,
не добавляет hints, не меняет ciphertext и не читает credentials или сеть.
Неизвестные opaque formats пропускаются, повреждённый известный checkpoint
возвращает ошибку. Feature объявляет наличие optional handler; провайдеры без
`supports_compaction` возвращают `None`, не обращаясь к авторизации или сети.

## Зафиксированные Источники

- OpenCode `77429f59823c8c6df9cfee95d4c663043b017f46`:
  [plugin/openai/codex.ts](https://github.com/anomalyco/opencode/blob/77429f59823c8c6df9cfee95d4c663043b017f46/packages/opencode/src/plugin/openai/codex.ts).
  Browser OAuth с PKCE/state, device-code endpoints, client id, token exchange,
  account id, Bearer/ChatGPT-Account-Id и `/backend-api/codex/responses`.
- Codex `0bbea86a6aae37b1f243676db4248000f04ad111`:
  [login](https://github.com/openai/codex/tree/0bbea86a6aae37b1f243676db4248000f04ad111/codex-rs/login/src),
  [Models endpoint](https://github.com/openai/codex/blob/0bbea86a6aae37b1f243676db4248000f04ad111/codex-rs/codex-api/src/endpoint/models.rs),
  [Responses request](https://github.com/openai/codex/blob/0bbea86a6aae37b1f243676db4248000f04ad111/codex-rs/codex-api/src/common.rs),
  [quota endpoint](https://github.com/openai/codex/blob/0bbea86a6aae37b1f243676db4248000f04ad111/codex-rs/backend-client/src/client/rate_limit_resets.rs),
  [quota mapping](https://github.com/openai/codex/blob/0bbea86a6aae37b1f243676db4248000f04ad111/codex-rs/backend-client/src/client.rs).
  Проверка auth/backend boundary и набора полей запроса. Общий Responses/SSE
  mapper Proteus сохраняет собственную ранее закреплённую provenance.
- Codex `67f0994b532b8740f14b5b738af7b7b2a915b1d6`:
  [Responses session identity](https://github.com/openai/codex/blob/67f0994b532b8740f14b5b738af7b7b2a915b1d6/codex-rs/core/src/client.rs),
  [проверка cache key и headers между ходами](https://github.com/openai/codex/blob/67f0994b532b8740f14b5b738af7b7b2a915b1d6/codex-rs/core/tests/suite/prompt_cache_key.rs).
  Разделение HTTP cache affinity и настраиваемого ключа в JSON body.
- [Официальная авторизация Codex](https://learn.chatgpt.com/docs/auth):
  ChatGPT subscription access отличается от API-key billing.
- [Модели Codex](https://learn.chatgpt.com/docs/models), проверено 2026-09-09:
  профиль выбирает `gpt-5.6-luna`; доступность зависит от аккаунта.

- [Codex app-server: rate limits](https://learn.chatgpt.com/docs/app-server#6-rate-limits-chatgpt),
  проверено 2026-09-10: `account/rateLimits/read` предоставляет отдельное чтение
  лимитов и несколько buckets через `rateLimitsByLimitId`. Proteus обращается
  к provider HTTP напрямую, не запускает Codex и не копирует его клиентский RPC DTO.

## Граница Адаптации

Proteus владеет своим workflow, tools, canonical history и journal. Provider
владеет OAuth, credentials и HTTP. Core не получает OpenAI auth DTO или tokens.
Client id соответствует OAuth-приложению Codex, как в OpenCode; отдельная
сессия Proteus не означает регистрацию нового OAuth-приложения.

Явные особенности этой реализации:

- Отдельный файл Proteus, без чтения или импорта credentials Codex/OpenCode.
  Атомарная запись и OS file lock координируют refresh между workers/peers.
  Нет keyring backend или общего host credential service.
- Access token обновляется за 60 секунд до expiry и один раз после HTTP 401.
  Refresh не повторяется вслепую. Уже начатая bounded refresh-транзакция
  завершается при отмене model invocation, пока жив worker; это предотвращает
  потерю нового refresh token. Аварийное завершение самого процесса между
  ротацией на сервере и записью файла всё ещё может потребовать нового входа.
- Login ограничен 15 минутами, отдельный HTTP auth request — 30 секундами;
  device polling ждёт server interval плюс 3 секунды. HTTP redirects отключены.
- Responses client строится сразу с окончательной transport policy: subscription
  запрещает redirects, обычный API сохраняет default reqwest policy; `http1_only`
  применяется в общем constructor после прежних config checks. Не создаётся
  промежуточный API connection pool, который пришлось бы сразу выбросить.
  Auth client остаётся отдельным; global cache и sharing между bindings нет.
- `originator`/User-Agent обозначают Proteus. Подписочный endpoint получает
  `store=false`, `stream=true`, без `max_output_tokens`. Как в OpenCode, этот
  output limit не отправляется провайдеру; локальные deadline/cancellation
  сохраняются. `stream=false` и внутренний complete собирают terminal из SSE
  без доставки промежуточных events; это не второй inference request.
- API credentials, non-stream error fallback и `prompt_cache_retention` в
  subscription config отклоняются. При 429 нет повторов, переключения на API
  или другую модель. Общие Responses error/canonical semantics сохраняются.
- Подписочный Responses transport передаёт `session-id` и `thread-id` из
  canonical `client_metadata` текущего запроса. Значения не берутся из
  настраиваемого `prompt_cache_key`: этот ключ управляет JSON body отдельно.
  Обычный OpenAI API не получает эти headers. Detached-запрос без conversation
  metadata остаётся допустимым; отсутствующие headers не выдумываются.
  Identity живёт в запросе, без общего cache между параллельными сессиями.
  Это восстанавливает session affinity, но не гарантирует cache hit.
  Отдельный upstream token `x-codex-turn-state` пока не сохраняется:
  для него нужен собственный lifecycle в пределах одного хода.
- Общий Responses mapper сохраняет `input_tokens_details.cached_tokens` и
  `cache_write_tokens` как canonical cache read/write counters. Отсутствующее
  поле остаётся неизвестным (`None`), явный ноль сохраняется как ноль;
  эти показатели не вычисляются из локального кеша журнала или контекста.
- Каталог запрашивается отдельным `GET /models?client_version=<версия Codex>`
  с теми же OAuth headers и однократным refresh после 401. Сервер показывает
  модель только клиентам не ниже её минимальной версии, поэтому отправляется
  версия upstream Codex (константа `CODEX_CLIENT_VERSION`), а не версия
  Proteus; ключ `client_version` в config провайдера переопределяет её без
  пересборки. Все remote entries
  сохраняются, `visibility` становится `hidden`, порядок задаёт `priority`.
  Из catalog не импортируются base instructions, tools или capabilities.
  В отличие от полного Codex ModelsManager здесь только memory cache на
  5 минут и общий deadline 30 секунд, включая ожидание cache lock другого
  читателя: нет disk cache, embedded model list,
  ETag merge или stale fallback при ошибке.
- Квота читается из `/backend-api/wham/usage`. Основная группа `codex` и все
  `additional_rate_limits` сохраняют свои окна, `used_percent`, длительности в
  секундах, абсолютные reset timestamps и признаки доступности; optional credits
  передаются без денежной интерпретации. Поля будущих provider HTTP ответов,
  не представленные в общем quota DTO, не публикуются в Core.
  Собственная адаптация Proteus: memory cache 30 секунд с coalescing, deadline
  30 секунд, без stale fallback. Cache hit сохраняет `observed_at`. HTTP 401
  допускает один refresh; другие ошибки возвращаются без тела ответа и повторов.
  Отдельный `quota_url` нужен для explicit endpoint override, а не выводится из
  Responses `base_url`. Дополнительных действий со spend/reset endpoint нет.
- `logout` удаляет только локальные credentials Proteus. `status` показывает
  наличие и срок access token, не проверяет доступность модели или остаток
  подписки по сети.

Browser/device OAuth, refresh и сетевой contract проверяются loopback fixtures.
Process regression проверяет tool loop, записанные результаты в журнале и
продолжение сессии после холодного запуска.
Эти проверки не доказывают доступ конкретного аккаунта к live backend; первый
настоящий вход и model request требуют аккаунта владельца.

## OpenCode Go

Реализация opencode_go обслуживает model/v1 через официальный совместимый
endpoint Responses в https://opencode.ai/inference/go/openai/v1. Привязку
к сессии передают заголовки OpenCode. Поток ответов и вызовов инструментов
обрабатывает существующий Rust-адаптер Responses. Ключ выбирается из настроек
подключения, затем из SQLite-базы OpenCode v2 (активная или последняя запись),
затем из OPENCODE_API_KEY. Запись OAuth требует отдельного механизма refresh.

Каталог текстовых моделей и их возможностей берётся из публичного
https://opencode.ai/inference/go/v1/models. Встроенный catalog-seed.json —
выбранные поля ответа этого API от 24 ноября 2026, включая дополнение MiniMax
M4 от 7 декабря, для автономного первого describe. После успешной проверки
каталога модуль сохраняет его публичные метаданные в пользовательском кэше
`proteus/opencode-go-catalog-v1.json`. Новый процесс использует этот снимок
для описания моделей, а уже запущенный может прочитать его при выборе ранее
неизвестной модели. Квоты и бюджеты используют те же API учётной записи, что и
components/model-runtime-js/opencode-go-quota.mjs. Настройки models_file и
models_url для каталога ModelsDev обслуживает прежний JS-адаптер.

Документация API: https://opencode.ai/docs/console/go/. Для сверки заголовков
и протоколов использованы исходники oc, ревизия 5f906f289ebe19bbcfff0296228a1d134870dd5c,
crates/oc-adapters/src/provider/context.rs и provider/protocol.rs.

### Скорость и мультимедиа Responses

Адаптер объявляет `service_tier` через `model.session_options.v1` у известных
моделей. Названия режимов соответствуют API. Если настройка подключения
не задана, поле не передаётся (`auto` для OpenAI, `default` для Codex). Выбор в чате имеет приоритет над профилем, не меняет
reasoning effort и не переносится на другие модели. Это **запрошенная**, а не
гарантированная скорость. Ускорение может стоить дороже. Для подписки ChatGPT
Fast передаётся как `priority`, стандартный режим опускает поле. У API
[Fast](https://developers.openai.com/api/docs/guides/fast-mode) передаётся как
`fast`, [Flex](https://developers.openai.com/api/docs/guides/flex-processing)
доступен на части старых моделей. Для Astra 6.3 не предлагайте Flex и
Ultrafast. Не повторяйте неуспешный Flex-запрос по другой цене автоматически.

Для GPT-6.3 Astra с поддержкой изображений MCP-мост `background_gui` из
Core с `--native-video` включает [чтение видео](https://developers.openai.com/api/docs/guides/tools-video-understanding)
только после успешного `record`. Модель получает клиентскую ссылку, а не
файл. Чтения и запросы метаданных идут через зарегистрированный инструмент
`background_gui__video_read` и обычную политику разрешений. В режиме `--video`
используются обычные вызовы с временными метками и кадрами; это вариант для
маршрутов без нативного чтения, в том числе если шлюз подписки его отклоняет.
