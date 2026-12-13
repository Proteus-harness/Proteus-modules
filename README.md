# Модули Proteus

Модель, инструменты, правила доступа и хранилище можно выбирать независимо.
[Core](https://github.com/Proteus-harness/Proteus-core) читает профиль и запускает
процессы. В этом репозитории находятся сами реализации и [каталог пакетов](proteus-catalog.json).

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


## Каталог в Desktop

Штатные модули уже входят в поставку. Свой пакет можно установить из ZIP
или подключить каталог `https://github.com/Proteus-harness/Proteus-modules.git`.
Выбирайте пакеты, совместимые с [версией Core](https://github.com/Proteus-harness/Proteus-core/blob/main/docs/compatibility.md).

## Сборка и проверка

Для одного модуля достаточно собрать его пакет. Например, для плана задачи

```sh
python3 scripts/test.py -p proteus-plan-tool-module
python3 package.py --package plan-tool
```

ZIP появится в `dist/`. В [справочнике пакетов](PACKAGES.md) описаны установка,
необязательные зависимости и проверка всего комплекта.

[Устройство модулей](docs/reference.md) · [Контракты Core](https://github.com/Proteus-harness/Proteus-core/blob/main/docs/architecture/modules.md) · [Происхождение кода](PACKAGES.md#эксперименты-и-происхождение)
