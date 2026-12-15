// The host sees zero-based sequences; only acknowledged deliveries count.
export function modelEventDelivery(hostCall) {
    let count = 0;
    return {
        get count() { return count; },
        async emit(event) {
            await hostCall("host.model.emit", { sequence: count, event });
            count++;
        },
    };
}
