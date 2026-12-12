# Порядок выполнения дочерних задач

Пакет `small-batches` оставляет параллельный запуск для групп до четырёх
независимых задач включительно. Более крупную группу Core выполняет
последовательно. Ограничение применяется ко всей группе без разбиения
на несколько очередей.

Для сборки архива выполните `python3 package.py --package small-batches`.
После установки выберите экспорт в профиле.

```toml
[agent_control]
surface = "task"
coordinator = "small_batches"

[components.coordinator]
command = "/opt/Proteus/bin/proteus-small-batches-module"
[components.coordinator.exports.agent_coordination.small_batches]

[module_config.agent_coordination.small_batches]
max_parallel_batch = 4
```

Если пакет зарегистрирован каталогом, сохраните его команду и экспорт.
Укажите только выбор координатора и при необходимости настройку
`max_parallel_batch`. Допустимы целые значения от 1 до 64. При значении
1 группа всегда обрабатывается последовательно.

Слот `agent_coordination/v1` получает по методу `schedule_tasks` только
количество задач, которым Core уже разрешил параллельный запуск. Ответ
`parallel` сохраняет это разрешение, `serial` ограничивает его. Проверку
ролей, права, лимиты процессов, отмену и порядок результатов обеспечивает
Core. В случае сбоя координатора текущая группа идёт последовательно.
