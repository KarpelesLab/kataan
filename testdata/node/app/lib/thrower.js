globalThis.__tries = (globalThis.__tries || 0) + 1;
throw new Error('try ' + globalThis.__tries);
