export function scriptedPiStream(events, finish) {
    return {
        [Symbol.asyncIterator]: events,
        async result() { return finish(); },
    };
}
