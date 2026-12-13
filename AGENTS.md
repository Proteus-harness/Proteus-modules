# Модули Proteus

Здесь живут реализации. Общие типы и права вызова задаёт
[контракт Core](https://github.com/Proteus-harness/Proteus-core/blob/main/docs/architecture/modules.md).
Цель — заменить реализацию из профиля, сохранив поведение остальных модулей.

- Пакет в `components/<id>-module` может предоставлять несколько функций. Каждая получает только права своего слота.
- Общая обвязка в `components/module-runtime` независима от реализаций. `components/process-module` объединяет их только для тестов.
- При переносе кода сохраняйте лицензию и источник. Совместимость с другим агентом проверяйте на одинаковых сценариях.
- Для одного пакета подходит `python3 scripts/test.py -p PACKAGE`. Для общей обвязки и контрактов есть `python3 scripts/test.py full`. Сборкой тестовых программ занимается скрипт.
- Выводы о скорости и памяти опираются на [сопоставимые измерения](docs/reference.md#стоимость-реализаций).

[Каталог, сборка и установка](PACKAGES.md) · [Совместимость](https://github.com/Proteus-harness/Proteus-core/blob/main/docs/compatibility.md)
