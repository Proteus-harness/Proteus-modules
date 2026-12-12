// Only the package knows which named routes are fixed. The custom template
// starts on the same route as Zen but keeps its route picker after a rename.
const key = {
    key: 'api_key', title: 'Ключ API',
    description: 'Необязательно. Без ключа из профиля используется авторизация OpenCode или переменная окружения. Введённый ключ сохранится в профиле.',
    value: { type: 'string', multiline: false, secret: true },
    default: null, required: false, advanced: false, unit: null,
};
const route = {
    key: 'provider', title: 'Маршрут OpenCode',
    description: 'ID провайдера из каталога OpenCode. Например, opencode-go для Go или opencode для Zen.',
    value: { type: 'string', multiline: false, secret: false },
    default: null, required: true, advanced: false, unit: null,
};

export function configSchema({ module_id, module_config: config }) {
    const id = config.provider;
    const title = id === 'opencode-go' ? 'OpenCode Go' : id === 'opencode' ? 'OpenCode Zen' : null;
    // The original custom template predates the persistent custom_route hint.
    const custom = config.custom_route ?? /^opencode-custom(?:-\d+)?$/.test(module_id);
    if (custom || !title) return { fields: [route, key] };
    return { fields: [
        { ...route, title: 'Тип подключения', description: '', advanced: true, default: id,
            value: { type: 'enum', options: [{ value: id, title }] } },
        key,
    ] };
}
