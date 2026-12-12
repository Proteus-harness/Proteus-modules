# Происхождение web-fetch

Поведение чтения одного URL, названия форматов и ограничение времени
сверены с [публичной справкой OpenCode](https://opencode.ai/docs/tools/#webfetch).
Обвязка SDK, правила загрузки и разбиение результата реализованы в Proteus.
Код адаптеров OpenCode в пакет не входит.

Для разбора HTML и преобразования в Markdown используется библиотека
[htmd 0.7.0](https://crates.io/crates/htmd/0.7.0) через Cargo.
Её [лицензия Apache 2.0](third_party/htmd/LICENSE) поставляется вместе с пакетом.
