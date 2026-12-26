// Collections whose first entry is looked up and removed again and again, which remember what is removed at the front.

test("the first key follows removals at the front, in the middle and by clear()", () => {
    const map = new Map();
    for (let i = 0; i < 100; ++i) map.set(i, i);
    const first = () => map.keys().next().value;
    // Removed ahead of the front, so the front passes them later.
    for (const key of [1, 2, 3, 5]) map.delete(key);
    expect(first()).toBe(0);
    map.delete(0);
    expect(first()).toBe(4);
    map.delete(4);
    expect(first()).toBe(6);
    map.set(4, "again");
    expect(first()).toBe(6);
    expect([...map.keys()].at(-1)).toBe(4);
    map.clear();
    expect(first()).toBeUndefined();
    map.set("a", 1);
    expect(first()).toBe("a");
});

test("a queue hands out every value in order over many compactions", () => {
    const set = new Set();
    let next = 0;
    let expected = 0;
    for (let round = 0; round < 3000; ++round) {
        for (let i = 0; i < 1 + (round % 3); ++i) set.add(next++);
        for (let i = 0; i < 1 + (round % 2) && set.size; ++i) {
            const value = set.values().next().value;
            if (value !== expected) expect().fail(`${value} came instead of ${expected}`);
            set.delete(value);
            ++expected;
        }
    }
    expect(set.size).toBe(next - expected);
});

test("an iterator goes on where it was while the front is removed under it", () => {
    const map = new Map();
    for (let i = 0; i < 50; ++i) map.set(i, i);
    const iterator = map.keys();
    expect(iterator.next().value).toBe(0);
    expect(iterator.next().value).toBe(1);
    for (let i = 0; i < 10; ++i) map.delete(i);
    expect(iterator.next().value).toBe(10);
    for (let i = 10; i < 49; ++i) map.delete(i);
    expect(iterator.next().value).toBe(49);
    map.set(50, 50);
    expect(iterator.next().value).toBe(50);
    expect(iterator.next().done).toBeTrue();
});

test("splice moves what is behind the elements that it removes", () => {
    const reference = (array, start, count, items) => [...array.slice(0, start), ...items, ...array.slice(start + count)];
    for (let length = 0; length < 12; ++length) {
        for (let start = 0; start <= length; ++start) {
            for (let count = 0; count <= length - start; ++count) {
                for (const items of [[], ["x"], ["x", "y", "z"]]) {
                    const array = Array.from({ length }, (_, i) => ({ i }));
                    const before = array.slice();
                    const removed = array.splice(start, count, ...items);
                    expect(removed).toEqual(before.slice(start, start + count));
                    expect(array).toEqual(reference(before, start, count, items));
                }
            }
        }
    }
});
