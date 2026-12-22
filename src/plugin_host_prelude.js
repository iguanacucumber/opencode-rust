"use strict";

// ===========================================================================
// Scoped Effect/Schema emulation (NOT full Effect parity).
// Supported combinators are listed in docs/r48-plugin-host.md and fail
// loudly through proxies for anything outside that subset.
// ===========================================================================

function __hostErrMsg(error) {
  if (error && typeof error === "object" && "message" in error) return String(error.message);
  try {
    return String(error);
  } catch (_) {
    return "error";
  }
}

function __hostLog(level, args) {
  if (typeof globalThis.__opencode_log !== "function") return;
  const text = args
    .map((arg) => {
      try {
        if (typeof arg === "string") return arg;
        if (arg instanceof Error) return arg.message;
        return JSON.stringify(arg);
      } catch (_) {
        return String(arg);
      }
    })
    .join(" ");
  try {
    globalThis.__opencode_log(level, text);
  } catch (_) {}
}

class __EffectFailure {
  constructor(error) {
    this.__effectFailure = true;
    this.error = error;
  }
}

function __isEffect(value) {
  return !!value && (typeof value === "object" || typeof value === "function") && value.__opencode_effect === true;
}

function __isThenable(value) {
  return !!value && !__isEffect(value) && (typeof value === "object" || typeof value === "function") && typeof value.then === "function";
}

function __then(value, fn) {
  if (__isThenable(value)) return value.then(fn);
  return fn(value);
}

function __newEnv() {
  let signal;
  try {
    signal = new AbortController().signal;
  } catch (_) {
    signal = {
      aborted: false,
      addEventListener() {},
      removeEventListener() {},
      throwIfAborted() {},
    };
  }
  return { finalizers: [], signal };
}

function __effect(run) {
  const eff = {
    __opencode_effect: true,
    _run: run,
    pipe(...fns) {
      let cur = this;
      for (const fn of fns) {
        if (typeof fn !== "function") throw new Error("Effect.pipe expects functions");
        const next = fn(cur);
        if (!__isEffect(next)) throw new Error("Effect.pipe callback did not return an Effect");
        cur = next;
      }
      return cur;
    },
    [Symbol.iterator]() {
      let yielded = false;
      const self = this;
      return {
        next(value) {
          if (!yielded) {
            yielded = true;
            return { done: false, value: self };
          }
          return { done: true, value };
        },
        throw(error) {
          throw error;
        },
        return(value) {
          return { done: true, value };
        },
      };
    },
  };
  return eff;
}

function __run(effect, env) {
  if (!__isEffect(effect)) throw new Error("Expected an Effect, got " + typeof effect);
  return effect._run(env || __newEnv());
}

function __unwrapFailure(error) {
  if (error && error.__effectFailure) {
    const inner = error.error;
    if (inner instanceof Error) throw inner;
    throw new Error(__hostErrMsg(inner));
  }
  throw error;
}

function __effectFromPromise(promise, catchFn) {
  return __effect(() => {
    let p;
    try {
      p = promise();
    } catch (error) {
      if (catchFn) throw new __EffectFailure(catchFn(error));
      throw error;
    }
    return Promise.resolve(p).then(undefined, (error) => {
      if (catchFn) throw new __EffectFailure(catchFn(error));
      throw error;
    });
  });
}

function __genStep(gen, res, env) {
  if (res.done) return res.value;
  const yielded = res.value;
  if (!__isEffect(yielded)) {
    throw new Error("Effect.gen yielded a non-Effect value (" + typeof yielded + "); use yield* Effect.succeed(...) for plain values");
  }
  let value;
  try {
    value = __run(yielded, env);
  } catch (error) {
    if (error && error.__effectFailure) return __genThrow(gen, error, env, true);
    return __genThrow(gen, error, env, false);
  }
  if (__isThenable(value)) {
    return value.then(
      (resolved) => __genStep(gen, gen.next(resolved), env),
      (error) => {
        if (error && error.__effectFailure) return __genThrow(gen, error, env, true);
        return __genThrow(gen, error, env, false);
      },
    );
  }
  return __genStep(gen, gen.next(value), env);
}

function __genThrow(gen, error, env, isFailure) {
  let res;
  try {
    res = gen.throw(isFailure ? error.error : error);
  } catch (_) {
    throw isFailure ? error : error;
  }
  if (res.done) return res.value;
  // The generator caught the error and yielded another effect.
  return __genStep(gen, res, env);
}

function __genResume(gen, res, env) {
  return __genStep(gen, res, env);
}

function __effectGen(fn) {
  return __effect((env) => {
    let gen;
    try {
      gen = fn();
    } catch (error) {
      throw error;
    }
    if (!gen || typeof gen.next !== "function") throw new Error("Effect.gen expects a generator function");
    return __genStep(gen, gen.next(undefined), env);
  });
}

function __effectMap(effect, fn) {
  return __effect((env) => __then(__run(effect, env), fn));
}

function __effectFlatMap(effect, fn) {
  return __effect((env) => {
    const mapped = __then(__run(effect, env), (value) => {
      const next = fn(value);
      if (!__isEffect(next)) throw new Error("Effect.flatMap callback did not return an Effect");
      return __run(next, env);
    });
    return mapped;
  });
}

function __effectCatchAll(effect, handler) {
  return __effect((env) => {
    const handle = (error) => {
      if (error && error.__effectFailure) {
        const next = handler(error.error);
        if (!__isEffect(next)) throw new Error("Effect.catch callback did not return an Effect");
        return __run(next, env);
      }
      throw error;
    };
    try {
      const result = __run(effect, env);
      if (__isThenable(result)) return result.then(undefined, handle);
      return result;
    } catch (error) {
      return handle(error);
    }
  });
}

function __effectAsVoid(effect) {
  return __effectMap(effect, () => undefined);
}

function __effectOrDie(effect) {
  return __effectCatchAll(effect, (error) => {
    if (error instanceof Error) throw error;
    throw new Error(__hostErrMsg(error));
  });
}

function __effectMapError(effect, fn) {
  return __effectCatchAll(effect, (error) => __effectFail(fn(error)));
}

function __effectTap(effect, fn) {
  return __effectFlatMap(effect, (value) => {
    const next = fn(value);
    if (!__isEffect(next)) return __effectSucceed(value);
    return __effectMap(next, () => value);
  });
}

function __effectFail(error) {
  return __effect(() => {
    throw new __EffectFailure(error);
  });
}

function __effectSucceed(value) {
  return __effect(() => value);
}

function __effectDie(error) {
  return __effect(() => {
    if (error instanceof Error) throw error;
    throw new Error(__hostErrMsg(error));
  });
}

function __effectSync(fn) {
  return __effect(() => fn());
}

function __effectSuspend(fn) {
  return __effect((env) => {
    const next = fn();
    if (!__isEffect(next)) throw new Error("Effect.suspend callback did not return an Effect");
    return __run(next, env);
  });
}

function __effectPromise(fn) {
  return __effect(() => {
    const value = fn();
    return Promise.resolve(value);
  });
}

function __effectTry(options) {
  if (typeof options === "function") {
    return __effect(() => {
      try {
        return options();
      } catch (error) {
        throw new __EffectFailure(error);
      }
    });
  }
  if (!options || typeof options.try !== "function") throw new Error("Effect.try expects { try, catch }");
  const catchFn = typeof options.catch === "function" ? options.catch : (error) => error;
  return __effect(() => {
    try {
      return options.try();
    } catch (error) {
      throw new __EffectFailure(catchFn(error));
    }
  });
}

function __effectTryPromise(options) {
  if (typeof options === "function") {
    return __effect(() => Promise.resolve(options()));
  }
  if (!options || typeof options.try !== "function") throw new Error("Effect.tryPromise expects { try, catch }");
  const catchFn = typeof options.catch === "function" ? options.catch : (error) => error;
  return __effect((env) => {
    let promise;
    try {
      promise = options.try(env ? env.signal : undefined);
    } catch (error) {
      throw new __EffectFailure(catchFn(error));
    }
    return Promise.resolve(promise).then(undefined, (error) => {
      throw new __EffectFailure(catchFn(error));
    });
  });
}

function __effectEither(effect) {
  return __effect((env) => {
    const onFailure = (error) => {
      if (error && error.__effectFailure) return { _tag: "Left", left: error.error };
      throw error;
    };
    try {
      const result = __run(effect, env);
      if (__isThenable(result)) return result.then((value) => ({ _tag: "Right", right: value }), onFailure);
      return { _tag: "Right", right: result };
    } catch (error) {
      return onFailure(error);
    }
  });
}

function __effectExit(effect) {
  return __effect((env) => {
    const onFailure = (error) => {
      if (error && error.__effectFailure) return { _tag: "Failure", cause: { _tag: "Fail", error: error.error } };
      return { _tag: "Failure", cause: { _tag: "Die", defect: error } };
    };
    try {
      const result = __run(effect, env);
      if (__isThenable(result)) {
        return result.then((value) => ({ _tag: "Success", value }), onFailure);
      }
      return { _tag: "Success", value: result };
    } catch (error) {
      return onFailure(error);
    }
  });
}

function __initialEnvWith(env) {
  return env || __newEnv();
}

function __effectForEach(items, fn) {
  return __effect((env) => {
    const list = Array.from(items);
    const out = [];
    let index = 0;
    const step = () => {
      if (index >= list.length) return out;
      const item = list[index++];
      let next;
      try {
        next = fn(item, index - 1);
      } catch (error) {
        throw error;
      }
      if (!__isEffect(next)) return __then(next, (value) => {
        out.push(value);
        return step();
      });
      return __then(__run(next, env), (value) => {
        out.push(value);
        return step();
      });
    };
    return step();
  });
}

function __effectAll(items) {
  if (Array.isArray(items)) {
    return __effectForEach(items, (item) => item);
  }
  if (items && typeof items === "object") {
    const keys = Object.keys(items);
    return __effectForEach(keys, (key) => items[key]).pipe(
      __effectMap((values) => {
        const out = {};
        keys.forEach((key, index) => {
          out[key] = values[index];
        });
        return out;
      }),
    );
  }
  throw new Error("Effect.all expects an array or record of Effects");
}

function __effectToPromise(effect) {
  return (async () => {
    try {
      const value = await __run(effect, __newEnv());
      return value;
    } catch (error) {
      __unwrapFailure(error);
    }
  })();
}

function __effectRunSync(effect) {
  try {
    const value = __run(effect, __newEnv());
    if (__isThenable(value)) throw new Error("Effect.runSync cannot execute an asynchronous effect; use Effect.runPromise");
    return value;
  } catch (error) {
    __unwrapFailure(error);
  }
}

function __hybridMethod(fn) {
  const wrapped = function (...args) {
    let result;
    try {
      result = fn.apply(this, args);
    } catch (error) {
      return __withThen(__effectFail(error));
    }
    if (__isEffect(result)) return __withThen(result);
    if (__isThenable(result)) return __withThen(__effect(() => result));
    return __withThen(__effectSucceed(result));
  };
  wrapped.__opencode_hybrid = true;
  return wrapped;
}

function __hybridDomain(domain) {
  const out = {};
  for (const key of Object.keys(domain)) {
    const value = domain[key];
    out[key] = typeof value === "function" && value.__opencode_hybrid !== true ? __hybridMethod(value) : value;
  }
  return out;
}

function __withThen(eff) {
  if (!__isEffect(eff)) return eff;
  if (typeof eff.then !== "function") {
    Object.defineProperty(eff, "then", {
      value: function (onFulfilled, onRejected) {
        return __effectToPromise(this).then(onFulfilled, onRejected);
      },
      enumerable: false,
      configurable: true,
    });
  }
  return eff;
}

const __effectBase = {
  gen: __effectGen,
  succeed: __effectSucceed,
  fail: __effectFail,
  die: __effectDie,
  dieMessage: (message) => __effectDie(new Error(String(message))),
  sync: __effectSync,
  suspend: __effectSuspend,
  promise: __effectPromise,
  try: __effectTry,
  tryPromise: __effectTryPromise,
  map: __effectMap,
  flatMap: __effectFlatMap,
  andThen(effect, next) {
    if (__isEffect(next)) return __effectFlatMap(effect, () => next);
    if (typeof next === "function") {
      return __effectFlatMap(effect, (value) => {
        const out = next(value);
        return __isEffect(out) ? out : __effectSucceed(out);
      });
    }
    return __effectMap(effect, () => next);
  },
  tap: __effectTap,
  as: (effect, value) => __effectMap(effect, () => value),
  asVoid: __effectAsVoid,
  orDie: __effectOrDie,
  catch: __effectCatchAll,
  catchAll: __effectCatchAll,
  catchTag(effect, tag, handler) {
    return __effectCatchAll(effect, (error) => {
      if (error && (error._tag === tag || error.name === tag)) {
        const out = handler(error);
        return __isEffect(out) ? out : __effectSucceed(out);
      }
      return __effectFail(error);
    });
  },
  catchDefect(effect, handler) {
    return __effect((env) => {
      try {
        const result = __run(effect, env);
        if (__isThenable(result)) {
          return result.then(undefined, (error) => {
            if (error && error.__effectFailure) throw error;
            const next = handler(error);
            return __run(__isEffect(next) ? next : __effectSucceed(next), env);
          });
        }
        return result;
      } catch (error) {
        if (error && error.__effectFailure) throw error;
        const next = handler(error);
        return __run(__isEffect(next) ? next : __effectSucceed(next), env);
      }
    });
  },
  mapError: __effectMapError,
  tapError(effect, fn) {
    return __effectCatchAll(effect, (error) => {
      const next = fn(error);
      if (!__isEffect(next)) return __effectFail(error);
      return __effectFlatMap(next, () => __effectFail(error));
    });
  },
  either: __effectEither,
  exit: __effectExit,
  forEach: __effectForEach,
  all: __effectAll,
  parallel: (effects) => __effectAll(effects),
  void: __effectSucceed(undefined),
  log: (...args) =>
    __effectSync(() => {
      __hostLog("info", args);
      return undefined;
    }),
  logInfo: (...args) =>
    __effectSync(() => {
      __hostLog("info", args);
      return undefined;
    }),
  logWarning: (...args) =>
    __effectSync(() => {
      __hostLog("warn", args);
      return undefined;
    }),
  logError: (...args) =>
    __effectSync(() => {
      __hostLog("error", args);
      return undefined;
    }),
  runPromise: (effect) => __effectToPromise(effect),
  runSync: __effectRunSync,
  runPromiseExit: (effect) => __effectToPromise(__effectExit(effect)),
  runSyncExit: (effect) => __effectRunSync(__effectExit(effect)),
  addFinalizer(finalizer) {
    return __effect((env) => {
      const environment = __initialEnvWith(env);
      environment.finalizers.push(() => {
        const next = typeof finalizer === "function" ? finalizer() : finalizer;
        if (__isEffect(next)) return __run(next, environment);
        return next;
      });
      return undefined;
    });
  },
  acquireRelease(acquire, release) {
    return __effect((env) => {
      const environment = __initialEnvWith(env);
      return __then(__run(acquire, environment), (value) => {
        environment.finalizers.push(() => {
          const next = release(value, {});
          if (__isEffect(next)) return __run(next, environment);
          return next;
        });
        return value;
      });
    });
  },
  scoped: (effect) => effect,
  provide: (effect) => effect,
  provideService: (effect) => effect,
  provideMerge: (effect) => effect,
  provideContext: (effect) => effect,
  uninterruptibleMask(fn) {
    const restore = (effect) => effect;
    return __effect((env) => {
      const next = fn(restore);
      return __run(next, env);
    });
  },
  annotateCurrentSpan: () => __effectSucceed(undefined),
  pipe(effect, ...fns) {
    let cur = effect;
    for (const fn of fns) cur = fn(cur);
    return cur;
  },
  forkScoped(effect) {
    return __effect(() => {
      try {
        const task = __effectToPromise(effect);
        if (__isThenable(task)) {
          task.catch((error) => __hostLog("error", ["forkScoped task failed", error]));
        }
      } catch (error) {
        __hostLog("error", ["forkScoped task failed", error]);
      }
      return undefined;
    });
  },
  fork(effect) {
    return this.forkScoped(effect);
  },
  forkChild(effect) {
    return this.forkScoped(effect);
  },
  runFork(effect) {
    return this.forkScoped(effect);
  },
  timeout: () => {
    throw new Error("Effect emulation does not support Effect.timeout");
  },
  retry: () => {
    throw new Error("Effect emulation does not support Effect.retry");
  },
};

const Effect = new Proxy(__effectBase, {
  get(target, prop) {
    if (prop in target) return target[prop];
    if (typeof prop === "symbol" || prop === "then") return undefined;
    throw new Error("Effect emulation does not support combinator: Effect." + String(prop));
  },
});

// ===========================================================================
// Minimal Effect Stream subset (event subscriptions and pipe combinators)
// ===========================================================================

function __streamWrap(factory) {
  const stream = {
    __opencode_stream: true,
    [Symbol.asyncIterator]() {
      const produced = factory();
      if (produced && typeof produced[Symbol.asyncIterator] === "function") {
        return produced[Symbol.asyncIterator]();
      }
      if (produced && typeof produced.next === "function") {
        return produced;
      }
      throw new Error("Stream factory did not return an iterator");
    },
    pipe(...fns) {
      let cur = this;
      for (const fn of fns) {
        if (typeof fn !== "function") throw new Error("Stream.pipe expects functions");
        cur = fn(cur);
      }
      return cur;
    },
  };
  return stream;
}

function __streamFromAsyncIterable(iterable) {
  if (!iterable || typeof iterable[Symbol.asyncIterator] !== "function") {
    throw new Error("Stream.fromAsyncIterable expects an AsyncIterable");
  }
  return __streamWrap(() => iterable[Symbol.asyncIterator]());
}

function __streamFromIterable(iterable) {
  return __streamWrap(() => {
    let iterator;
    if (iterable && typeof iterable[Symbol.iterator] === "function") iterator = iterable[Symbol.iterator]();
    else if (iterable && typeof iterable[Symbol.asyncIterator] === "function") return iterable[Symbol.asyncIterator]();
    else throw new Error("Stream.fromIterable expects an Iterable");
    return {
      next() {
        const item = iterator.next();
        return Promise.resolve(item && typeof item.then === "function" ? item : item);
      },
      return() {
        if (iterator && typeof iterator.return === "function") {
          const out = iterator.return();
          if (out && typeof out.then === "function") return out;
        }
        return Promise.resolve({ done: true, value: undefined });
      },
    };
  });
}

function __streamDual(streamOrArg, maybeArg, fallback) {
  if (streamOrArg && typeof streamOrArg[Symbol.asyncIterator] === "function") {
    return fallback(streamOrArg, maybeArg);
  }
  return (stream) => fallback(stream, streamOrArg);
}

function __streamTake(stream, count) {
  const limit = Math.max(0, Number(count) || 0);
  return __streamWrap(() => {
    const iterator = stream[Symbol.asyncIterator]();
    let seen = 0;
    return {
      async next() {
        if (seen >= limit) {
          return { done: true, value: undefined };
        }
        const item = await iterator.next();
        if (item.done) return item;
        seen += 1;
        return item;
      },
      async return() {
        if (iterator.return) await iterator.return();
        return { done: true, value: undefined };
      },
    };
  });
}

function __streamMap(stream, fn) {
  return __streamWrap(() => {
    const iterator = stream[Symbol.asyncIterator]();
    return {
      async next() {
        const item = await iterator.next();
        if (item.done) return item;
        const next = fn(item.value);
        return { done: false, value: __isThenable(next) ? await next : next };
      },
      async return() {
        if (iterator.return) await iterator.return();
        return { done: true, value: undefined };
      },
    };
  });
}

function __streamFilter(stream, predicate) {
  return __streamWrap(() => {
    const iterator = stream[Symbol.asyncIterator]();
    return {
      async next() {
        while (true) {
          const item = await iterator.next();
          if (item.done) return item;
          let keep = predicate(item.value);
          if (__isThenable(keep)) keep = await keep;
          if (keep) return item;
        }
      },
      async return() {
        if (iterator.return) await iterator.return();
        return { done: true, value: undefined };
      },
    };
  });
}

function __streamMapEffect(stream, fn) {
  return __streamWrap(() => {
    const iterator = stream[Symbol.asyncIterator]();
    return {
      async next() {
        const item = await iterator.next();
        if (item.done) return item;
        let next = fn(item.value);
        if (__isEffect(next)) next = await __effectToPromise(next);
        else if (__isThenable(next)) next = await next;
        return { done: false, value: next };
      },
      async return() {
        if (iterator.return) await iterator.return();
        return { done: true, value: undefined };
      },
    };
  });
}

function __streamFlatMap(stream, fn) {
  return __streamWrap(() => {
    const outer = stream[Symbol.asyncIterator]();
    let inner;
    return {
      async next() {
        while (true) {
          if (inner) {
            const item = await inner.next();
            if (!item.done) return item;
            inner = undefined;
          }
          const outerItem = await outer.next();
          if (outerItem.done) return outerItem;
          let next = fn(outerItem.value);
          if (__isEffect(next)) next = await __effectToPromise(next);
          if (next && typeof next[Symbol.asyncIterator] === "function") inner = next[Symbol.asyncIterator]();
          else if (next && typeof next[Symbol.iterator] === "function") inner = __streamFromIterable(next)[Symbol.asyncIterator]();
          else inner = __streamFromIterable([next])[Symbol.asyncIterator]();
        }
      },
      async return() {
        if (inner && inner.return) await inner.return();
        if (outer.return) await outer.return();
        return { done: true, value: undefined };
      },
    };
  });
}

function __streamRunForEach(stream, fn) {
  return __effect((env) =>
    (async () => {
      const iterator = stream[Symbol.asyncIterator]();
      try {
        while (true) {
          const item = await iterator.next();
          if (item.done) break;
          let result = fn(item.value);
          if (__isEffect(result)) result = __run(result, env);
          if (__isThenable(result)) await result;
        }
      } finally {
        if (iterator.return) {
          try {
            await iterator.return();
          } catch (_) {}
        }
      }
    })(),
  );
}

function __streamRunCollect(stream) {
  return __effect(() =>
    (async () => {
      const iterator = stream[Symbol.asyncIterator]();
      const out = [];
      try {
        while (true) {
          const item = await iterator.next();
          if (item.done) break;
          out.push(item.value);
        }
      } finally {
        if (iterator.return) {
          try {
            await iterator.return();
          } catch (_) {}
        }
      }
      return out;
    })(),
  );
}

function __streamRunDrain(stream) {
  return __effect(() =>
    (async () => {
      const iterator = stream[Symbol.asyncIterator]();
      try {
        while (true) {
          const item = await iterator.next();
          if (item.done) break;
        }
      } finally {
        if (iterator.return) {
          try {
            await iterator.return();
          } catch (_) {}
        }
      }
    })(),
  );
}

function __streamRunCount(stream) {
  return __effect(() =>
    (async () => {
      const iterator = stream[Symbol.asyncIterator]();
      let count = 0;
      try {
        while (true) {
          const item = await iterator.next();
          if (item.done) break;
          count += 1;
        }
      } finally {
        if (iterator.return) {
          try {
            await iterator.return();
          } catch (_) {}
        }
      }
      return count;
    })(),
  );
}

function __streamRunHead(stream) {
  return __effect(() =>
    (async () => {
      const iterator = stream[Symbol.asyncIterator]();
      try {
        const item = await iterator.next();
        if (item.done) return { _tag: "None" };
        return { _tag: "Some", value: item.value };
      } finally {
        if (iterator.return) {
          try {
            await iterator.return();
          } catch (_) {}
        }
      }
    })(),
  );
}

const Stream = {
  fromAsyncIterable: __streamFromAsyncIterable,
  fromIterable: __streamFromIterable,
  make: (...items) => __streamFromIterable(items),
  empty: __streamFromIterable([]),
  never: __streamWrap(() => ({ [Symbol.asyncIterator]() { return { next: () => new Promise(() => {}) }; } })),
  take(streamOrCount, maybeCount) {
    if (arguments.length >= 2 || (streamOrCount && typeof streamOrCount[Symbol.asyncIterator] === "function")) {
      return __streamTake(streamOrCount, maybeCount);
    }
    return (stream) => __streamTake(stream, streamOrCount);
  },
  drop(streamOrCount, maybeCount) {
    const build = (stream, count) => {
      const limit = Math.max(0, Number(count) || 0);
      return __streamWrap(() => {
        const iterator = stream[Symbol.asyncIterator]();
        let dropped = 0;
        return {
          async next() {
            while (dropped < limit) {
              const skipped = await iterator.next();
              dropped += 1;
              if (skipped.done) return skipped;
            }
            return iterator.next();
          },
          async return() {
            if (iterator.return) await iterator.return();
            return { done: true, value: undefined };
          },
        };
      });
    };
    if (arguments.length >= 2 || (streamOrCount && typeof streamOrCount[Symbol.asyncIterator] === "function")) {
      return build(streamOrCount, maybeCount);
    }
    return (stream) => build(stream, streamOrCount);
  },
  map(streamOrFn, maybeFn) {
    return __streamDual(streamOrFn, maybeFn, (stream, fn) => __streamMap(stream, fn));
  },
  mapEffect(streamOrFn, maybeFn) {
    return __streamDual(streamOrFn, maybeFn, (stream, fn) => __streamMapEffect(stream, fn));
  },
  filter(streamOrFn, maybeFn) {
    return __streamDual(streamOrFn, maybeFn, (stream, fn) => __streamFilter(stream, fn));
  },
  flatMap(streamOrFn, maybeFn) {
    return __streamDual(streamOrFn, maybeFn, (stream, fn) => __streamFlatMap(stream, fn));
  },
  tap(streamOrFn, maybeFn) {
    return __streamDual(streamOrFn, maybeFn, (stream, fn) =>
      __streamMap(stream, (value) => {
        const result = fn(value);
        if (__isEffect(result) || __isThenable(result)) {
          return __effectToPromise(__isEffect(result) ? result : __effectSucceed(result)).then(() => value);
        }
        return value;
      }),
    );
  },
  runForEach(streamOrFn, maybeFn) {
    if (arguments.length >= 2) return __streamRunForEach(streamOrFn, maybeFn);
    return (stream) => __streamRunForEach(stream, streamOrFn);
  },
  runCollect(stream) {
    return __streamRunCollect(stream);
  },
  runDrain(stream) {
    return __streamRunDrain(stream);
  },
  runCount(stream) {
    return __streamRunCount(stream);
  },
  runHead(stream) {
    return __streamRunHead(stream);
  },
};
globalThis.__opencode_stream = Stream;

function __unsupportedFamily(name) {
  return new Proxy(
    { __unsupportedFamily: name },
    {
      get(target, prop) {
        if (prop in target) return target[prop];
        if (typeof prop === "symbol" || prop === "then") return undefined;
        throw new Error("Effect emulation does not support " + name + "." + String(prop));
      },
    },
  );
}

// ===========================================================================
// Schema subset
// ===========================================================================

class __SchemaIssuesError extends Error {
  constructor(issues) {
    super(issues.join("\n"));
    this.name = "SchemaIssuesError";
    this.issues = issues;
    this.__isIssues = true;
  }
}

function __schema(desc) {
  const obj = {
    __opencode_schema: true,
    __desc: desc,
    pipe(...fns) {
      let cur = this;
      for (const fn of fns) {
        if (typeof fn !== "function") throw new Error("Schema.pipe expects functions");
        const next = fn(cur);
        if (!next || next.__opencode_schema !== true) throw new Error("Schema.pipe callback did not return a schema");
        cur = next;
      }
      return cur;
    },
    annotate(annotation) {
      const next = Object.assign({}, this.__desc);
      if (annotation && typeof annotation === "object") {
        if (annotation.description !== undefined) next.description = annotation.description;
        if (annotation.title !== undefined) next.title = annotation.title;
        if (annotation.default !== undefined) next.defaultLiteral = annotation.default;
        if (annotation.examples !== undefined) next.examples = annotation.examples;
      }
      return __schema(next);
    },
    check(filter) {
      const next = Object.assign({}, this.__desc);
      next.checks = (next.checks || []).concat([filter]);
      return __schema(next);
    },
    toJSON() {
      return { __effectSchema: true, json: __toJsonSchema(this) };
    },
  };
  return obj;
}

function __isSchema(value) {
  return !!value && value.__opencode_schema === true;
}

function __stringSchema(desc) {
  return __schema(Object.assign({ kind: "string" }, desc || {}));
}

function __toJsonSchema(schema) {
  if (!schema) return {};
  if (schema.__opencode_schema !== true) {
    if (typeof schema === "object" && (schema.type || schema.properties || schema.required || schema.anyOf || schema.enum || schema.const)) return schema;
    return {};
  }
  const desc = schema.__desc;
  const base = {};
  if (desc.description !== undefined) base.description = desc.description;
  if (desc.title !== undefined) base.title = desc.title;
  if (desc.defaultLiteral !== undefined) base.default = desc.defaultLiteral;
  switch (desc.kind) {
    case "string": {
      const out = Object.assign({ type: "string" }, base);
      if (desc.trim) out.__trim = true;
      const checks = desc.checks || [];
      for (const check of checks) {
        if (check && typeof check === "object" && typeof check.__pattern === "string") out.pattern = check.__pattern;
      }
      return out;
    }
    case "number":
      return Object.assign({ type: "number" }, base);
    case "integer":
      return Object.assign({ type: "integer" }, base);
    case "boolean":
      return Object.assign({ type: "boolean" }, base);
    case "null":
      return Object.assign({ type: "null" }, base);
    case "unknown":
    case "any":
    case "json":
      return base;
    case "never":
      return Object.assign({ not: {} }, base);
    case "literal": {
      if (desc.values.length === 1) return Object.assign({ const: desc.values[0] }, base);
      return Object.assign({ enum: desc.values }, base);
    }
    case "array":
      return Object.assign({ type: "array", items: __toJsonSchema(desc.item) }, base);
    case "tuple":
      return Object.assign({ type: "array", prefixItems: desc.items.map(__toJsonSchema) }, base);
    case "struct": {
      const properties = {};
      const required = [];
      for (const key of Object.keys(desc.fields)) {
        const field = desc.fields[key];
        properties[key] = __toJsonSchema(field);
        const fieldDesc = field && field.__desc ? field.__desc : {};
        if (!fieldDesc.optional && !fieldDesc.optionalKey && !fieldDesc.hasDefault) required.push(key);
      }
      return Object.assign({ type: "object", properties, additionalProperties: false }, base, required.length ? { required } : {});
    }
    case "record":
      return Object.assign({ type: "object", additionalProperties: __toJsonSchema(desc.value) }, base);
    case "union": {
      const members = desc.members.map(__toJsonSchema);
      return Object.assign({ anyOf: members }, base);
    }
    case "optional":
      return Object.assign({}, __toJsonSchema(desc.inner), base);
    default:
      return base;
  }
}

function __validateEffectSchemaSync(schema, value, path, issues) {
  const desc = schema.__desc;
  const label = path || "$";
  if (desc.hasDefault && value === undefined) {
    try {
      value = __runSync(desc.defaultEffect);
    } catch (error) {
      if (error && error.__effectFailure) {
        const inner = error.error;
        throw inner instanceof Error ? inner : new Error(__hostErrMsg(inner));
      }
      throw error;
    }
  }
  if (value === undefined) {
    if (desc.kind === "undefined" || desc.kind === "unknown" || desc.kind === "any" || desc.optional || desc.optionalKey) return undefined;
    issues.push(label + ": missing required value");
    return value;
  }
  if (value === null && desc.kind !== "null" && desc.kind !== "unknown" && desc.kind !== "any") {
    issues.push(label + ": expected " + desc.kind);
    return value;
  }
  switch (desc.kind) {
    case "string": {
      if (typeof value !== "string") {
        issues.push(label + ": expected string");
        return value;
      }
      if (desc.trim) value = value.trim();
      break;
    }
    case "number":
      if (typeof value !== "number" || Number.isNaN(value)) {
        issues.push(label + ": expected number");
        return value;
      }
      break;
    case "integer":
      if (typeof value !== "number" || !Number.isInteger(value)) {
        issues.push(label + ": expected integer");
        return value;
      }
      break;
    case "boolean":
      if (typeof value !== "boolean") {
        issues.push(label + ": expected boolean");
        return value;
      }
      break;
    case "null":
      if (value !== null) issues.push(label + ": expected null");
      break;
    case "unknown":
    case "any":
    case "json":
      break;
    case "never":
      issues.push(label + ": expected never");
      break;
    case "literal":
      if (!desc.values.some((item) => item === value)) issues.push(label + ": must equal one of literal values");
      break;
    case "array": {
      if (!Array.isArray(value)) {
        issues.push(label + ": expected array");
        return value;
      }
      const out = [];
      value.forEach((item, index) => {
        const before = issues.length;
        out.push(__validateEffectSchemaSync(desc.item, item, label + "[" + index + "]", issues));
        if (issues.length > before) out[out.length - 1] = item;
      });
      value = out;
      break;
    }
    case "struct": {
      if (value === null || typeof value !== "object" || Array.isArray(value)) {
        issues.push(label + ": expected object");
        return value;
      }
      const out = {};
      for (const key of Object.keys(value)) out[key] = value[key];
      for (const key of Object.keys(desc.fields)) {
        const field = desc.fields[key];
        const fieldDesc = field.__desc || {};
        if (!(key in value) || value[key] === undefined) {
          if (fieldDesc.hasDefault) {
            const result = __validateEffectSchemaSync(field, undefined, "$." + key, issues);
            if (result !== undefined) out[key] = result;
            continue;
          }
          if (fieldDesc.optional || fieldDesc.optionalKey || fieldDesc.kind === "undefined") continue;
          issues.push("$." + key + ": missing required property");
          continue;
        }
        const before = issues.length;
        const result = __validateEffectSchemaSync(field, value[key], "$." + key, issues);
        if (issues.length === before) out[key] = result;
      }
      value = out;
      break;
    }
    case "record": {
      if (value === null || typeof value !== "object" || Array.isArray(value)) {
        issues.push(label + ": expected object");
        return value;
      }
      const out = {};
      for (const key of Object.keys(value)) {
        const before = issues.length;
        out[key] = __validateEffectSchemaSync(desc.value, value[key], label + "." + key, issues);
        if (issues.length > before) out[key] = value[key];
      }
      value = out;
      break;
    }
    case "union": {
      let matched = false;
      let firstValue = value;
      for (const member of desc.members) {
        const local = [];
        const result = __validateEffectSchemaSync(member, value, label, local);
        if (!local.length) {
          matched = true;
          firstValue = result;
          break;
        }
      }
      if (!matched) issues.push(label + ": did not match any union member");
      value = firstValue;
      break;
    }
    case "optional":
      return __validateEffectSchemaSync(desc.inner, value, path, issues);
    default:
      break;
  }
  const checks = desc.checks || [];
  for (const check of checks) {
    const filter = check && typeof check === "object" ? check.__opencode_filter || check : null;
    if (typeof filter !== "function") continue;
    let verdict;
    try {
      verdict = filter(value);
    } catch (error) {
      throw error;
    }
    if (verdict === false) {
      issues.push(label + ": failed schema check");
    } else if (typeof verdict === "string") {
      issues.push(label + ": " + verdict);
    } else if (verdict && typeof verdict === "object" && verdict.message) {
      issues.push(label + ": " + String(verdict.message));
    }
  }
  return value;
}

function __validateEffectSchema(schema, value) {
  const issues = [];
  const result = __validateEffectSchemaSync(schema, value, "$", issues);
  if (issues.length) throw new __SchemaIssuesError(issues);
  return result;
}

let __runSync = __effectRunSync;

function __makeFilter(fn) {
  if (typeof fn !== "function") throw new Error("Schema.makeFilter expects a function");
  return { __opencode_filter: fn };
}

function __isPattern(regex) {
  if (!(regex instanceof RegExp)) throw new Error("Schema.isPattern expects a RegExp");
  return {
    __opencode_filter: (value) => typeof value === "string" && regex.test(value),
    __pattern: regex.source,
  };
}

const __schemaBase = {
  String: __stringSchema(),
  Trim: __stringSchema({ trim: true }),
  Number: __schema({ kind: "number" }),
  Int: __schema({ kind: "integer" }),
  Boolean: __schema({ kind: "boolean" }),
  Null: __schema({ kind: "null" }),
  Undefined: __schema({ kind: "undefined" }),
  Void: __schema({ kind: "undefined" }),
  Unknown: __schema({ kind: "unknown" }),
  Any: __schema({ kind: "any" }),
  Json: __schema({ kind: "json" }),
  Never: __schema({ kind: "never" }),
  Literal: (value) => __schema({ kind: "literal", values: [value] }),
  Literals: (values) => __schema({ kind: "literal", values: Array.from(values) }),
  optional(schema) {
    const next = Object.assign({}, schema.__desc);
    next.optional = true;
    return __schema(next);
  },
  optionalKey(schema) {
    const next = Object.assign({}, schema.__desc);
    next.optional = true;
    next.optionalKey = true;
    return __schema(next);
  },
  NullOr(schema) {
    return __schemaBase.Union([schema, __schemaBase.Null]);
  },
  UndefinedOr(schema) {
    return __schemaBase.Union([schema, __schemaBase.Undefined]);
  },
  Array(item) {
    const actual = item && item.item && !item.__opencode_schema ? item.item : item;
    return __schema({ kind: "array", item: actual || __schemaBase.Unknown });
  },
  Tuple(items) {
    const list = Array.isArray(items) ? items : Array.from(arguments);
    return __schema({ kind: "tuple", items: list });
  },
  Record(first, second) {
    let key = first;
    let value = second;
    if (first && !first.__opencode_schema && typeof first === "object" && !Array.isArray(first)) {
      key = first.key;
      value = first.value;
    }
    return __schema({ kind: "record", key: key || __schemaBase.String, value: value || __schemaBase.Unknown });
  },
  Struct(fields) {
    if (!fields || typeof fields !== "object") throw new Error("Schema.Struct expects a field record");
    return __schema({ kind: "struct", fields });
  },
  Union(members) {
    const list = Array.isArray(members) ? members : Array.from(arguments);
    return __schema({ kind: "union", members: list });
  },
  withDecodingDefault(effect) {
    return (schema) => {
      const next = Object.assign({}, schema.__desc);
      next.hasDefault = true;
      next.defaultEffect = effect;
      return __schema(next);
    };
  },
  withDefault(effect) {
    return (schema) => {
      const next = Object.assign({}, schema.__desc);
      next.hasDefault = true;
      next.defaultEffect = effect;
      return __schema(next);
    };
  },
  makeFilter: __makeFilter,
  isPattern: __isPattern,
  isSchema: __isSchema,
  asSchema: (schema) => schema,
  toType: (schema) => schema,
  toJsonSchemaDocument(schema) {
    return { schema: __toJsonSchema(schema), definitions: {} };
  },
  toJsonSchema: __toJsonSchema,
  decodeUnknownEffect(schema) {
    return (value) =>
      __effect(() => {
        try {
          return __validateEffectSchema(schema, value);
        } catch (error) {
          throw new __EffectFailure(error);
        }
      });
  },
  encodeUnknownEffect(schema) {
    return (value) =>
      __effect(() => {
        try {
          return __validateEffectSchema(schema, value);
        } catch (error) {
          throw new __EffectFailure(error);
        }
      });
  },
  encodeEffect(schema) {
    return __schemaBase.encodeUnknownEffect(schema);
  },
  decodeEffect(schema) {
    return __schemaBase.decodeUnknownEffect(schema);
  },
  decodeUnknownOption(schema) {
    return (value) => {
      try {
        return __optionSome(__validateEffectSchema(schema, value));
      } catch (_) {
        return __optionNone;
      }
    };
  },
  decodeUnknownSync(schema) {
    return (value) => __validateEffectSchema(schema, value);
  },
  encodeUnknownSync(schema) {
    return (value) => __validateEffectSchema(schema, value);
  },
};

const Schema = new Proxy(__schemaBase, {
  get(target, prop) {
    if (prop in target) return target[prop];
    if (typeof prop === "symbol" || prop === "then") return undefined;
    throw new Error("Schema emulation does not support: Schema." + String(prop));
  },
});

// ===========================================================================
// Option / Result minimal
// ===========================================================================

function __optionSome(value) {
  const opt = { _tag: "Some", value, pipe(...fns) { let cur = this; for (const fn of fns) cur = fn(cur); return cur; } };
  return opt;
}
const __optionNone = { _tag: "None", pipe(...fns) { let cur = this; for (const fn of fns) cur = fn(cur); return cur; } };
const Option = {
  some: __optionSome,
  none: () => __optionNone,
  isSome: (opt) => !!opt && opt._tag === "Some",
  isNone: (opt) => !opt || opt._tag === "None",
  getOrUndefined: (opt) => (opt && opt._tag === "Some" ? opt.value : undefined),
  getOrElse: (opt, fn) => (opt && opt._tag === "Some" ? opt.value : fn()),
  fromNullable: (value) => (value === null || value === undefined ? __optionNone : __optionSome(value)),
  map: (opt, fn) => (opt && opt._tag === "Some" ? __optionSome(fn(opt.value)) : __optionNone),
  flatMap: (opt, fn) => (opt && opt._tag === "Some" ? fn(opt.value) : __optionNone),
  match: (opt, handlers) => (opt && opt._tag === "Some" ? handlers.onSome(opt.value) : handlers.onNone()),
};

const Result = {
  succeed: (value) => ({ _tag: "Success", success: value }),
  fail: (error) => ({ _tag: "Failure", failure: error }),
  isSuccess: (r) => !!r && r._tag === "Success",
  isFailure: (r) => !!r && r._tag === "Failure",
  getOrUndefined: (r) => (r && r._tag === "Success" ? r.success : undefined),
  try: (fn) => {
    try {
      return Result.succeed(fn());
    } catch (error) {
      return Result.fail(error);
    }
  },
};

// ===========================================================================
// Minimal Fetch Response + Bun.spawn emulation for worktree plugins
// ===========================================================================

if (typeof globalThis.Response === "undefined") {
  globalThis.Response = class Response {
    constructor(body, init) {
      this.status = init && typeof init.status === "number" ? init.status : 200;
      this.statusText = init && typeof init.statusText === "string" ? init.statusText : "";
      this.ok = this.status >= 200 && this.status < 300;
      this.headers = (init && init.headers) || {};
      this._deferred = undefined;
      if (body === undefined || body === null) {
        this._body = "";
      } else if (typeof body === "string") {
        this._body = body;
      } else if (body instanceof Uint8Array) {
        this._body = new TextDecoder().decode(body);
      } else if (body && typeof body.text === "function") {
        this._deferred = body;
      } else if (body && body.buffer) {
        this._body = new TextDecoder().decode(new Uint8Array(body.buffer));
      } else {
        this._body = String(body);
      }
    }
    async text() {
      if (this._deferred) return String(await this._deferred.text());
      return this._body === undefined ? "" : String(this._body);
    }
    async json() {
      return JSON.parse(await this.text());
    }
    async arrayBuffer() {
      const text = await this.text();
      return new TextEncoder().encode(text).buffer;
    }
  };
}

if (typeof globalThis.Bun === "undefined") {
  globalThis.Bun = {
    spawn(command, options) {
      if (!Array.isArray(command) || command.length === 0) throw new Error("Bun.spawn expects a non-empty argv array");
      const opt = options && typeof options === "object" ? options : {};
      if (opt.signal && opt.signal.aborted) {
        const aborted = new Error("Aborted");
        aborted.name = "AbortError";
        throw aborted;
      }
      if (typeof globalThis.__opencode_spawn !== "function") {
        throw new Error("Bun.spawn is not available in this plugin host");
      }
      const spawnOptions = {};
      if (typeof opt.cwd === "string") spawnOptions.cwd = opt.cwd;
      if (opt.env && typeof opt.env === "object") spawnOptions.env = opt.env;
      const raw = globalThis.__opencode_spawn(JSON.stringify(command.map((value) => String(value))), JSON.stringify(spawnOptions));
      let result;
      try {
        result = JSON.parse(String(raw));
      } catch (error) {
        throw new Error("Bun.spawn returned invalid result: " + __hostErrMsg(error));
      }
      if (opt.signal && opt.signal.aborted) {
        const aborted = new Error("Aborted");
        aborted.name = "AbortError";
        throw aborted;
      }
      return {
        exited: Promise.resolve(typeof result.code === "number" ? result.code : -1),
        stdout: typeof result.stdout === "string" ? result.stdout : "",
        stderr: typeof result.stderr === "string" ? result.stderr : "",
        pid: 0,
        kill() {},
      };
    },
  };
}

// ===========================================================================
// Tool.Error + shims exposed to modules
// ===========================================================================

class __ToolError extends Error {
  constructor(options) {
    const message = typeof options === "string" ? options : (options && options.message !== undefined ? String(options.message) : "Tool failed");
    super(message);
    this.name = "Tool.Error";
    this._tag = "Tool.Error";
    this.__isToolError = true;
    if (options && typeof options === "object") {
      if (options.error !== undefined) this.error = options.error;
      if (options.metadata !== undefined) this.metadata = options.metadata;
    }
  }
}

function __isToolError(error) {
  return !!error && (error instanceof __ToolError || error.__isToolError === true || error._tag === "Tool.Error");
}

const __Tool = {
  Error: __ToolError,
  idempotent(execute) {
    const fn = (input, context) => execute(input, context);
    fn.__idempotent = true;
    return fn;
  },
  durable(options) {
    if (!options || typeof options.start !== "function" || typeof options.wait !== "function") {
      throw new Error("Tool.durable expects { start, wait, cancel }");
    }
    const fn = (input, context) =>
      __effectFlatMap(__effectSuspend(() => options.start(input, context)), (data) =>
        __effectSuspend(() => options.wait(data, context)),
      );
    fn.__durable = options;
    return fn;
  },
  isIdempotent: (fn) => typeof fn === "function" && fn.__idempotent === true,
  durablePhases: (fn) => (typeof fn === "function" ? fn.__durable : undefined),
};

function __checkRpcReserved(definition) {
  const methods = (definition && definition.methods) || {};
  for (const method of Object.values(methods)) {
    const errors = (method && typeof method === "object" && method.errors) || {};
    for (const name of Object.keys(errors)) {
      if (name.startsWith("rpc.")) throw new Error("rpc error name reserved: " + name);
    }
  }
  return definition;
}

class __WorktreeOperationError extends Error {
  constructor(options) {
    const value = typeof options === "string" ? { message: options } : (options && typeof options === "object" ? options : {});
    super(value.message === undefined ? "Worktree operation failed" : String(value.message));
    this.name = "Worktree.OperationError";
    this._tag = "Worktree.OperationError";
    this.__isWorktreeOperationError = true;
    if (value.forceRequired !== undefined) {
      this.forceRequired = value.forceRequired === true;
      this.data = { message: this.message, ...(this.forceRequired ? { forceRequired: true } : {}) };
    } else {
      this.data = { message: this.message };
    }
  }
}

const __Worktree = {
  OperationError: __WorktreeOperationError,
  StrategyID: { make: (value) => String(value) },
};

globalThis.__opencode_shim = {
  Plugin: { define: (plugin) => plugin, definePlugin: (plugin) => plugin },
  Rpc: { define: __checkRpcReserved },
  Tool: __Tool,
  Worktree: __Worktree,
};

globalThis.__opencode_effect = Effect;
globalThis.__opencode_schema = Schema;
globalThis.__opencode_option = Option;
globalThis.__opencode_result = Result;
globalThis.__opencode_unsupported_family = __unsupportedFamily;

globalThis.__opencode_settle_effect = async (value) => {
  let settled = await value;
  if (__isEffect(settled)) {
    settled = await __effectToPromise(settled);
  }
  return settled;
};

// RPC handlers in Effect-flavour plugins return Effect values; run them
// at the handler boundary so the existing outcome protocol sees JSON.
if (typeof globalThis.__opencode_rpc_call === "function") {
  const __baseRpcCall = globalThis.__opencode_rpc_call;
  globalThis.__opencode_rpc_call = async (id, method, input) => {
    const outcome = await __baseRpcCall(id, method, input);
    if (outcome && outcome.kind === "ok" && __isEffect(outcome.output)) {
      try {
        outcome.output = await __effectToPromise(outcome.output);
      } catch (error) {
        return { kind: "defect", detail: __hostErrMsg(error) };
      }
    }
    return outcome;
  };
}

// Plugin RPC schema calls go through __applySchema. Effect Schema objects
// are validated here; JSON/Standard schemas keep the existing path.
if (typeof globalThis.__applySchema === "function") {
  const __baseApplySchema = globalThis.__applySchema;
  globalThis.__applySchema = async (schema, value) => {
    if (__isEffect(value)) value = await __effectToPromise(value);
    if (__isSchema(schema)) return __validateEffectSchema(schema, value);
    return await __baseApplySchema(schema, value);
  };
}

// ===========================================================================
// Plugin host registries: tools, commands, hooks, artifact providers
// ===========================================================================

const __hostCurrentPlugin = () => Number(globalThis.__hostCurrentPluginIndex || -1);

const __host = {
  pluginIndex: -1,
  toolTransforms: [],
  toolState: { tools: new Map(), namespaces: new Map(), errors: [] },
  commandTransforms: [],
  commandState: new Map(),
  hooks: [],
  artifactTransforms: [],
  artifactState: { providers: new Map(), defaultId: undefined, errors: [] },
  worktreeBoot: globalThis.__opencode_boot_meta || null,
  worktreeTransforms: [],
  worktreeState: { strategies: new Map(), selected: undefined, errors: [] },
  worktreeProjects: new Map(),
  actions: [],
  nextRegistrationId: 1,
  busStreams: new Set(),
};

// Mirror the current-plugin index set by plugin_rpc so registrations are
// attributable for rollback.
const __baseSetCurrentPlugin = globalThis.__opencode_set_current_plugin;
globalThis.__opencode_set_current_plugin = (index) => {
  globalThis.__hostCurrentPluginIndex = Number(index);
  if (typeof __baseSetCurrentPlugin === "function") __baseSetCurrentPlugin(index);
};

function __eventTypeKnown(type) {
  if (type.startsWith("rpc.")) return true;
  const known = globalThis.__opencode_known_event_types;
  if (!Array.isArray(known)) return true;
  return known.includes(type);
}

function __eventTypesMatch(filter, eventType) {
  if (!filter) return true;
  for (const wanted of filter) {
    if (wanted === eventType) return true;
    if (wanted.endsWith(".*") && eventType.startsWith(wanted.slice(0, -1))) return true;
  }
  return false;
}

function __makeBusEventStream(pluginIndex, pluginId, requestedTypes) {
  let filter = null;
  let dead = false;
  if (requestedTypes !== null) {
    const known = [];
    const unknown = [];
    for (const type of requestedTypes) {
      if (__eventTypeKnown(type)) known.push(type);
      else unknown.push(type);
    }
    if (unknown.length) {
      __hostLog("warn", ["ignoring unknown event types", { pluginID: pluginId, types: unknown }]);
    }
    if (known.length === 0) dead = true;
    filter = known;
  }
  const queue = [];
  const waiters = [];
  let done = false;
  let started = false;
  let subId = null;
  let entry = null;
  const finish = () => {
    if (done) return;
    done = true;
    queue.length = 0;
    if (entry) {
      __host.busStreams.delete(entry);
      entry = null;
    }
    if (subId !== null && typeof globalThis.__opencode_event_unregister === "function") {
      try {
        globalThis.__opencode_event_unregister(subId);
      } catch (_) {}
    }
    subId = null;
    while (waiters.length) {
      const resolve = waiters.shift();
      resolve({ value: undefined, done: true });
    }
  };
  const start = () => {
    if (started || done) return;
    started = true;
    if (dead) return;
    if (typeof globalThis.__opencode_event_register === "function") {
      try {
        subId = Number(
          globalThis.__opencode_event_register(filter === null ? "" : JSON.stringify(filter)),
        );
      } catch (_) {
        subId = null;
      }
    }
    entry = {
      owner: pluginIndex,
      filter,
      finish,
      deliver(event) {
        if (done) return;
        if (waiters.length) {
          const resolve = waiters.shift();
          resolve({ value: event, done: false });
          return;
        }
        if (queue.length >= __MAX_PLUGIN_EVENT_QUEUE) {
          queue.shift();
        }
        queue.push(event);
      },
    };
    __host.busStreams.add(entry);
  };
  const iterator = {
    next() {
      start();
      if (done) return Promise.resolve({ value: undefined, done: true });
      if (queue.length) return Promise.resolve({ value: queue.shift(), done: false });
      return new Promise((resolve) => waiters.push(resolve));
    },
    return() {
      finish();
      return Promise.resolve({ value: undefined, done: true });
    },
    [Symbol.asyncIterator]() {
      return this;
    },
  };
  const stream = {
    __opencode_stream: true,
    [Symbol.asyncIterator]() {
      return iterator;
    },
    pipe(...fns) {
      let cur = this;
      for (const fn of fns) {
        if (typeof fn !== "function") throw new Error("Stream.pipe expects functions");
        cur = fn(cur);
      }
      return cur;
    },
  };
  return stream;
}

const __MAX_PLUGIN_EVENT_QUEUE = 1024;

function __makeEventDomain(pluginIndex, pluginId) {
  const subscribe = (options) => {
    let requested = null;
    if (options && Object.prototype.hasOwnProperty.call(options, "types")) {
      const raw = options.types;
      if (raw !== undefined && raw !== null) {
        const list = Array.isArray(raw) ? raw : [raw];
        requested = list.map(String).filter((type) => type.length > 0);
        if (requested.length === 0) requested = null;
      }
    }
    return __makeBusEventStream(pluginIndex, pluginId, requested);
  };
  subscribe.__opencode_hybrid = true;
  return { subscribe };
}

globalThis.__opencode_deliver_bus_event = (eventText) => {
  let event;
  try {
    event = JSON.parse(String(eventText));
  } catch (_) {
    return;
  }
  if (!event || typeof event !== "object" || typeof event.type !== "string") return;
  for (const entry of Array.from(__host.busStreams)) {
    if (!__eventTypesMatch(entry.filter, event.type)) continue;
    try {
      entry.deliver(event);
    } catch (error) {
      __hostLog("error", ["event subscriber failed", error]);
    }
  }
};

function __normalizeName(name) {
  return String(name).replace(/[^a-zA-Z0-9_-]/g, "_");
}

function __effectiveToolId(tool) {
  const namespace = tool && tool.options && tool.options.namespace;
  const base = __normalizeName(tool && tool.name !== undefined ? tool.name : "");
  return namespace === undefined || namespace === null
    ? base
    : String(namespace).replaceAll(".", "_") + "_" + base;
}

function __cloneTool(tool) {
  const copy = Object.assign({}, tool);
  if (copy.options && typeof copy.options === "object") {
    const opts = Object.assign({}, copy.options);
    if (opts.codemode && typeof opts.codemode === "object") opts.codemode = Object.assign({}, opts.codemode);
    copy.options = opts;
  }
  return copy;
}

function __validateToolDefinition(tool, id) {
  if (!tool || typeof tool !== "object") return "Invalid tool definition: expected object";
  if (typeof tool.name !== "string" || !tool.name) return "Invalid tool name: " + String(tool.name);
  if (typeof tool.description !== "string") return "Invalid tool definition " + id + ": description must be a string";
  if (typeof tool.execute !== "function") return "Invalid tool definition " + id + ": execute must be a function";
  const namespace = tool.options && tool.options.namespace;
  if (namespace !== undefined && (typeof namespace !== "string" || !/^[a-zA-Z0-9_.-]+$/.test(namespace))) {
    return "Invalid tool namespace: " + JSON.stringify(namespace);
  }
  return null;
}

function __makeToolEditor(state, transformErrors) {
  const editor = {
    list() {
      return Array.from(state.tools.values());
    },
    get(id) {
      return state.tools.get(String(id));
    },
    namespace(namespace) {
      if (!namespace || typeof namespace.name !== "string" || !/^[a-zA-Z0-9_.-]+$/.test(namespace.name)) {
        transformErrors.push({ kind: "namespace", name: namespace && namespace.name, message: "Invalid tool namespace: " + JSON.stringify(namespace && namespace.name) });
        return;
      }
      state.namespaces.set(namespace.name, { name: namespace.name, description: String(namespace.description || "") });
    },
    add(tool) {
      if (!tool || typeof tool !== "object") throw new Error("editor.add expects a tool object");
      const id = __effectiveToolId(tool);
      const normalized = __cloneTool(tool);
      if (normalized.input === undefined || normalized.input === null) normalized.input = {};
      normalized.id = id;
      const error = __validateToolDefinition(normalized, id);
      if (error) {
        transformErrors.push({ kind: "tool", name: normalized.name, message: error });
        return;
      }
      if (id === "execute") {
        transformErrors.push({ kind: "tool", name: normalized.name, message: 'Tool name "execute" is reserved for CodeMode' });
        return;
      }
      state.tools.set(id, normalized);
    },
    update(id, update) {
      const key = String(id);
      const current = state.tools.get(key);
      if (!current) return;
      const draft = __cloneTool(current);
      update(draft);
      draft.name = current.name;
      draft.id = key;
      const currentNamespace = current.options && current.options.namespace;
      if ((draft.options && draft.options.namespace) !== currentNamespace) {
        draft.options = Object.assign({}, draft.options, { namespace: currentNamespace });
      }
      const error = __validateToolDefinition(draft, key);
      if (error) {
        transformErrors.push({ kind: "tool", name: draft.name, message: error });
        return;
      }
      state.tools.set(key, draft);
    },
    remove(id) {
      const key = String(id);
      const current = state.tools.get(key);
      state.tools.delete(key);
      return current;
    },
  };
  return editor;
}

function __rebuildTools(throwOnError, targetEntries) {
  const transforms = targetEntries || __host.toolTransforms;
  const state = { tools: new Map(), namespaces: new Map(), errors: [] };
  for (const entry of transforms) {
    const snapshotTools = new Map(state.tools);
    const snapshotNamespaces = new Map(state.namespaces);
    const editor = __makeToolEditor(state, state.errors);
    try {
      const result = entry.callback(editor);
      if (__isEffect(result)) {
        throw new Error("tool.transform callback must be synchronous");
      }
      if (__isThenable(result)) {
        throw new Error("tool.transform callback must be synchronous");
      }
    } catch (error) {
      state.tools = snapshotTools;
      state.namespaces = snapshotNamespaces;
      const message = "tool.transform failed: " + __hostErrMsg(error);
      state.errors.push({ kind: "tool", name: entry.plugin, message });
      if (throwOnError) throw new Error(message);
      __hostLog("warn", ["tool.transform failed", message]);
    }
  }
  __host.toolState = state;
  return state;
}

function __rebuildCommands(throwOnError, targetEntries) {
  const transforms = targetEntries || __host.commandTransforms;
  const state = new Map();
  for (const entry of transforms) {
    const snapshot = new Map(state);
    const editor = {
      add(definition) {
        if (!definition || typeof definition !== "object") throw new Error("command editor.add expects an object");
        if (typeof definition.name !== "string" || !definition.name) throw new Error("command name is required");
        if (typeof definition.execute !== "function") throw new Error("command execute must be a function: " + definition.name);
        state.set(definition.name, {
          name: definition.name,
          description: definition.description === undefined ? undefined : String(definition.description),
          execute: definition.execute,
          plugin: entry.plugin,
        });
      },
    };
    try {
      const result = entry.callback(editor);
      if (__isThenable(result) || __isEffect(result)) throw new Error("command.transform callback must be synchronous");
    } catch (error) {
      __host.commandState = snapshot;
      const message = "command.transform failed: " + __hostErrMsg(error);
      if (throwOnError) throw new Error(message);
      __hostLog("warn", [message]);
    }
  }
  __host.commandState = state;
  return state;
}

function __rebuildArtifacts(throwOnError, targetEntries) {
  const transforms = targetEntries || __host.artifactTransforms;
  const state = { providers: new Map(), defaultId: undefined, errors: [] };
  for (const entry of transforms) {
    const snapshotProviders = new Map(state.providers);
    const snapshotDefault = state.defaultId;
    const editor = {
      add(definition) {
        if (!definition || typeof definition !== "object") throw new Error("artifact editor.add expects an object");
        if (typeof definition.id !== "string" || !definition.id) throw new Error("artifact provider id is required");
        if (definition.id === "local") return; // built-in local is never replaceable
        state.providers.set(definition.id, Object.assign({}, definition));
      },
      remove(id) {
        if (String(id) === "local") return;
        state.providers.delete(String(id));
      },
      default: {
        get() {
          return state.defaultId;
        },
        set(providerID) {
          if (providerID === undefined) {
            state.defaultId = undefined;
            return;
          }
          state.defaultId = String(providerID);
        },
      },
    };
    try {
      const result = entry.callback(editor);
      if (__isThenable(result) || __isEffect(result)) throw new Error("artifact.transform callback must be synchronous");
    } catch (error) {
      state.providers = snapshotProviders;
      state.defaultId = snapshotDefault;
      const message = "artifact.transform failed: " + __hostErrMsg(error);
      state.errors.push({ message });
      if (throwOnError) throw new Error(message);
      __hostLog("warn", [message]);
    }
  }
  __host.artifactState = state;
  return state;
}

function __registerTransform(kind, plugin, callback) {
  if (typeof callback !== "function") throw new Error(kind + ".transform expects a callback function");
  const entry = { id: __host.nextRegistrationId++, plugin, callback };
  if (kind === "tool") {
    __host.toolTransforms.push(entry);
    try {
      __rebuildTools(true);
    } catch (error) {
      __host.toolTransforms = __host.toolTransforms.filter((item) => item !== entry);
      __rebuildTools(false);
      throw error;
    }
  } else if (kind === "command") {
    __host.commandTransforms.push(entry);
    try {
      __rebuildCommands(true);
    } catch (error) {
      __host.commandTransforms = __host.commandTransforms.filter((item) => item !== entry);
      __rebuildCommands(false);
      throw error;
    }
  } else if (kind === "artifact") {
    __host.artifactTransforms.push(entry);
    try {
      __rebuildArtifacts(true);
    } catch (error) {
      __host.artifactTransforms = __host.artifactTransforms.filter((item) => item !== entry);
      __rebuildArtifacts(false);
      throw error;
    }
  } else if (kind === "worktree") {
    __host.worktreeTransforms.push(entry);
    try {
      __rebuildWorktreeStrategies(true);
    } catch (error) {
      __host.worktreeTransforms = __host.worktreeTransforms.filter((item) => item !== entry);
      __rebuildWorktreeStrategies(false);
      throw error;
    }
  }
  return {
    dispose: async () => {
      if (kind === "tool") {
        __host.toolTransforms = __host.toolTransforms.filter((item) => item !== entry);
        __rebuildTools(false);
      } else if (kind === "command") {
        __host.commandTransforms = __host.commandTransforms.filter((item) => item !== entry);
        __rebuildCommands(false);
      } else if (kind === "artifact") {
        __host.artifactTransforms = __host.artifactTransforms.filter((item) => item !== entry);
        __rebuildArtifacts(false);
      } else if (kind === "worktree") {
        __host.worktreeTransforms = __host.worktreeTransforms.filter((item) => item !== entry);
        __rebuildWorktreeStrategies(false);
      }
    },
  };
}

function __syncHostHooks() {
  if (typeof globalThis.__opencode_sync_hooks === "function") {
    const keys = [];
    for (const entry of __host.hooks) keys.push(entry.domain + "\u0000" + entry.name);
    globalThis.__opencode_sync_hooks(keys);
  }
}

function __registerHook(domain, plugin, name, callback, options) {
  if (typeof callback !== "function") throw new Error(domain + ".hook expects a callback function");
  const entry = {
    id: __host.nextRegistrationId++,
    domain,
    name: String(name),
    plugin,
    callback,
    options: options && typeof options === "object" ? Object.assign({}, options) : undefined,
  };
  __host.hooks.push(entry);
  __syncHostHooks();
  return {
    dispose: async () => {
      __host.hooks = __host.hooks.filter((item) => item !== entry);
      __syncHostHooks();
    },
  };
}

async function __settlePluginResult(value) {
  let settled = await value;
  if (__isEffect(settled)) settled = await __effectToPromise(settled);
  return settled;
}

function __normalizeContentForHost(content) {
  if (typeof content === "string") {
    return { contentText: content, content: [{ type: "text", text: content }] };
  }
  if (Array.isArray(content)) {
    const parts = [];
    const texts = [];
    for (const part of content) {
      if (typeof part === "string") {
        parts.push({ type: "text", text: part });
        texts.push(part);
      } else if (part && typeof part === "object") {
        if (part.type === "text") {
          const text = String(part.text === undefined ? "" : part.text);
          parts.push({ type: "text", text });
          texts.push(text);
        } else if (part.type === "file") {
          parts.push(Object.assign({}, part));
          if (part.uri) texts.push(String(part.uri));
        } else {
          parts.push(Object.assign({}, part));
        }
      }
    }
    return { contentText: texts.join("\n"), content: parts };
  }
  return { contentText: undefined, content: [] };
}

function __stringifyForModel(value) {
  if (value === undefined) return "";
  if (typeof value === "string") return value;
  try {
    const text = JSON.stringify(value);
    return text === undefined ? String(value) : text;
  } catch (_) {
    return String(value);
  }
}

function __toolHookEvent(name, info, context, input) {
  const event = {
    tool: name,
    codemode: !!(context && context.codemode),
    sessionID: context && context.sessionID,
    agent: context && context.agent,
    messageID: context && context.messageID,
    id: context && context.id,
    input,
  };
  if (info) event.info = info;
  return event;
}

async function __invokeToolHooks(hookName, event) {
  const hooks = __host.hooks.filter((entry) => entry.domain === "tool" && entry.name === hookName);
  for (const entry of hooks) {
    try {
      await __settlePluginResult(entry.callback(event));
    } catch (error) {
      throw error;
    }
  }
  return event;
}

async function __callPluginTool(toolId, input, context) {
  __rebuildTools(false);
  let id = String(toolId);
  let tool = __host.toolState.tools.get(id);
  if (!tool) {
    return { kind: "error", message: 'No tool named "' + id + '" is currently available. Please use a tool from the available tool list.' };
  }
  let hookEvent = __toolHookEvent(id, tool, context || {}, input);
  try {
    await __invokeToolHooks("execute.before", hookEvent);
  } catch (error) {
    const message = __hostErrMsg(error);
    const errorResult = { kind: "error", message };
    if (__isToolError(error) && error.metadata !== undefined) errorResult.metadata = error.metadata;
    return errorResult;
  }
  if (hookEvent.tool !== undefined && String(hookEvent.tool) !== id) {
    id = String(hookEvent.tool);
    tool = __host.toolState.tools.get(id);
    if (!tool) return { kind: "error", message: 'Tool is not available for this request: ' + id };
  }
  input = hookEvent.input;
  // Decode/validate input through the shared schema path.
  try {
    if (typeof globalThis.__applySchema === "function") {
      input = await globalThis.__applySchema(tool.input, input);
    }
  } catch (error) {
    const message = error && error.__isIssues ? error.message : __hostErrMsg(error);
    return { kind: "error", message: 'Invalid arguments for tool "' + id + '":\n' + message };
  }
  const abortSignal = context && context.signal ? context.signal : undefined;
  let signal;
  try {
    signal = new AbortController().signal;
  } catch (_) {
    signal = { aborted: false, addEventListener() {}, removeEventListener() {}, throwIfAborted() {} };
  }
  const progressUpdates = [];
  const toolContext = {
    sessionID: context && context.sessionID,
    agent: context && context.agent,
    messageID: context && context.messageID,
    id: context && context.id,
    codemode: !!(context && context.codemode),
    signal,
    progress: async (update) => {
      progressUpdates.push(update);
    },
    cancel: undefined,
    tool: {
      call: async () => {
        throw new Error("Tool context tool.call is not available in plugin host slice");
      },
    },
  };
  let raw;
  try {
    raw = await __settlePluginResult(tool.execute(input, toolContext));
  } catch (error) {
    const message = __hostErrMsg(error);
    const errorResult = { kind: "error", message };
    if (__isToolError(error)) {
      if (error.metadata !== undefined) errorResult.metadata = error.metadata;
      if (error.error !== undefined) errorResult.detail = undefined;
    }
    const errorEvent = Object.assign(__toolHookEvent(id, tool, context || {}, input), {
      status: "error",
      error: { _tag: "Tool.Error", message, ...(errorResult.metadata === undefined ? {} : { metadata: errorResult.metadata }) },
    });
    try {
      await __invokeToolHooks("execute.after", errorEvent);
    } catch (_) {}
    const finalError = errorEvent.error || { message };
    const finalResult = { kind: "error", message: String(finalError.message !== undefined ? finalError.message : finalError) };
    if (finalError.metadata !== undefined) finalResult.metadata = finalError.metadata;
    return finalResult;
  }
  let resultShape;
  let text;
  if (typeof raw === "string") {
    const normalized = __normalizeContentForHost(raw);
    resultShape = { content: normalized.content };
    text = normalized.contentText;
  } else if (raw === undefined) {
    resultShape = { content: [{ type: "text", text: "" }] };
    text = "";
  } else if (raw && typeof raw === "object" && !Array.isArray(raw) && ("content" in raw || "output" in raw || "metadata" in raw)) {
    const normalized = __normalizeContentForHost(raw.content);
    resultShape = {};
    if (raw.content !== undefined) resultShape.content = normalized.content;
    if ("output" in raw) resultShape.output = raw.output;
    if (raw.metadata !== undefined) resultShape.metadata = raw.metadata;
    text = normalized.contentText !== undefined
      ? normalized.contentText
      : __stringifyForModel("output" in raw ? raw.output : raw);
  } else {
    resultShape = { output: raw, content: [{ type: "text", text: __stringifyForModel(raw) }] };
    text = __stringifyForModel(raw);
  }
  // Output schema validation, matching upstream's "declared output" rule.
  if (tool.output !== undefined && tool.output !== null) {
    if (!("output" in resultShape)) {
      const message = "Tool did not return its declared output";
      const errorEvent = Object.assign(__toolHookEvent(id, tool, context || {}, input), {
        status: "error",
        error: { _tag: "Tool.Error", message },
      });
      try { await __invokeToolHooks("execute.after", errorEvent); } catch (_) {}
      return { kind: "error", message };
    }
    try {
      resultShape.output = await globalThis.__applySchema(tool.output, resultShape.output);
      if (text === "" || text === undefined) text = __stringifyForModel(resultShape.output);
    } catch (error) {
      const message = "Tool returned an invalid value for its output schema: " + __hostErrMsg(error);
      const errorEvent = Object.assign(__toolHookEvent(id, tool, context || {}, input), {
        status: "error",
        error: { _tag: "Tool.Error", message },
      });
      try { await __invokeToolHooks("execute.after", errorEvent); } catch (_) {}
      return { kind: "error", message };
    }
  }
  const completedEvent = Object.assign(__toolHookEvent(id, tool, context || {}, input), {
    status: "completed",
    result: resultShape,
  });
  try {
    await __invokeToolHooks("execute.after", completedEvent);
  } catch (error) {
    return { kind: "error", message: __hostErrMsg(error) };
  }
  const finalResult = completedEvent.result || resultShape;
  let finalText = text;
  if (finalResult && typeof finalResult === "object" && "content" in finalResult && finalResult.content !== undefined) {
    finalText = __normalizeContentForHost(finalResult.content).contentText;
    if (finalText === undefined) finalText = __stringifyForModel(finalResult.output);
  }
  return { kind: "ok", result: finalResult, text: finalText === undefined ? "" : String(finalText) };
}

function __toolMetadata(tool) {
  const metadata = {
    id: tool.id,
    name: tool.name,
    description: tool.description,
    parameters: __toJsonSchema(tool.input),
  };
  if (tool.output !== undefined && tool.output !== null) metadata.output_schema = __toJsonSchema(tool.output);
  if (tool.options && typeof tool.options === "object") {
    if (tool.options.namespace !== undefined) metadata.namespace = tool.options.namespace;
    if (tool.options.permission !== undefined) metadata.permission = tool.options.permission;
    if (tool.options.codemode !== undefined) metadata.codemode = tool.options.codemode;
  }
  return metadata;
}

function __makeToolDomain(pluginIndex) {
  return {
    async transform(callback) {
      return __registerTransform("tool", pluginIndex, callback);
    },
    async reload() {
      __rebuildTools(false);
    },
    async list() {
      __rebuildTools(false);
      return Array.from(__host.toolState.tools.values());
    },
    async hook(name, callback) {
      if (name !== "execute.before" && name !== "execute.after") throw new Error("unsupported tool hook: " + String(name));
      return __registerHook("tool", pluginIndex, name, callback);
    },
  };
}

function __makeCommandDomain(pluginIndex) {
  return {
    async transform(callback) {
      return __registerTransform("command", pluginIndex, callback);
    },
    async reload() {
      __rebuildCommands(false);
    },
    async list() {
      __rebuildCommands(false);
      return Array.from(__host.commandState.values()).map((item) => {
        const info = { name: item.name };
        if (item.description !== undefined) info.description = item.description;
        return info;
      });
    },
  };
}

function __makePermissionDomain(pluginIndex) {
  return {
    async hook(name, callback) {
      if (name !== "evaluate") throw new Error("unsupported permission hook: " + String(name));
      return __registerHook("permission", pluginIndex, name, callback);
    },
    async list() {
      return [];
    },
    async get() {
      return undefined;
    },
    async reply() {
      throw new Error("permission.reply is not available in plugin host slice");
    },
    async assert() {
      throw new Error("permission.assert is not available in plugin host slice");
    },
  };
}

function __queueAction(action) {
  __host.actions.push(action);
}

function __sessionUnavailable(method) {
  const error = new Error("session." + method + " is not available in plugin host slice");
  return __withThen(__effectDie(error));
}

function __sessionHostCall(op, payload) {
  if (typeof globalThis.__opencode_session !== "function") {
    throw new Error("session." + op + " is not available on this host");
  }
  const raw = globalThis.__opencode_session(String(op), JSON.stringify(payload || {}));
  let parsed;
  try {
    parsed = JSON.parse(String(raw));
  } catch (error) {
    throw new Error("session." + op + " returned an invalid response: " + __hostErrMsg(error));
  }
  if (parsed && typeof parsed === "object" && parsed.error !== undefined) {
    throw new Error(String(parsed.error));
  }
  return parsed && typeof parsed === "object" ? parsed.value : undefined;
}

function __makeSessionDomain(pluginIndex, locationDirectory) {
  const supportedHooks = new Set([
    "prompt",
    "context",
    "generate",
    "compaction",
    "title",
    "retry",
    "experimental.step",
    "experimental.idle",
    "experimental.model.resolve",
  ]);
  const session = {
    async hook(name, callback, options) {
      if (!supportedHooks.has(String(name))) throw new Error("unsupported session hook in plugin host slice: " + String(name));
      return __registerHook("session", pluginIndex, name, callback, options);
    },
    async list(input) {
      try {
        return __sessionHostCall("list", input || {}) || { location: { directory: locationDirectory }, data: [] };
      } catch (_) {
        return { location: { directory: locationDirectory }, data: [] };
      }
    },
    prompt(input) {
      const eff = __effect(() => {
        __queueAction({ type: "session.prompt", input });
        return { id: "queued", sessionID: input && input.sessionID, payload: { text: input && input.text } };
      });
      return __withThen(eff);
    },
    create(input) {
      return __sessionHostCall("create", input || {});
    },
    get(input) {
      return __sessionHostCall("get", input || {});
    },
    remove(input) {
      return __sessionHostCall("remove", input || {});
    },
    command(input) {
      return __sessionHostCall("command", input || {});
    },
    interrupt(input) {
      return __sessionHostCall("interrupt", input || {});
    },
    synthetic(input) {
      return __sessionHostCall("synthetic", input || {});
    },
    switchAgent(input) {
      return __sessionHostCall("switchAgent", input || {});
    },
    switchModel(input) {
      return __sessionHostCall("switchModel", input || {});
    },
    update(input) {
      return __sessionHostCall("update", input || {});
    },
    move(input) {
      return __sessionHostCall("move", input || {});
    },
    generate(input) {
      return __sessionHostCall("generate", input || {});
    },
    compact(input) {
      return __sessionHostCall("compact", input || {});
    },
    context(input) {
      return __sessionHostCall("context", input || {});
    },
    wait(input) {
      return __sessionHostCall("wait", input || {});
    },
  };
  return session;
}

function __makeArtifactDomain(pluginIndex) {
  return {
    async transform(callback) {
      return __registerTransform("artifact", pluginIndex, callback);
    },
    async reload() {
      __rebuildArtifacts(false);
    },
  };
}

// ===========================================================================
// Worktree plugin engine (Rust plugin host)
// ===========================================================================

function __worktreeBootMeta() {
  return __host.worktreeBoot || globalThis.__opencode_boot_meta || null;
}

function __worktreeSetBoot(boot) {
  if (!boot || typeof boot !== "object") return;
  __host.worktreeBoot = boot;
  globalThis.__opencode_boot_meta = boot;
}

function __worktreePid(boot) {
  const meta = boot || __worktreeBootMeta();
  return String(meta && meta.projectID ? meta.projectID : "global");
}

function __worktreeProject(pid) {
  const key = String(pid || "global");
  if (!__host.worktreeProjects.has(key)) {
    __host.worktreeProjects.set(key, { storage: new Map(), rows: new Map() });
  }
  return __host.worktreeProjects.get(key);
}

function __worktreeMkdirp(path) {
  if (typeof globalThis.__opencode_fs_mkdir !== "function") return;
  const ok = globalThis.__opencode_fs_mkdir(String(path));
  if (ok === false) throw new Error("Failed to create worktree directory: " + String(path));
}

function __worktreeCanonical(path) {
  if (typeof globalThis.__opencode_fs_realpath === "function") {
    try {
      return String(globalThis.__opencode_fs_realpath(String(path)));
    } catch (_) {}
  }
  return String(path);
}

function __worktreeExists(path) {
  if (typeof globalThis.__opencode_fs_exists === "function") {
    try {
      return !!globalThis.__opencode_fs_exists(String(path));
    } catch (_) {}
  }
  return false;
}

function __worktreeJoin(base, name) {
  const left = String(base).replace(/[\\/]+$/, "");
  const right = String(name).replace(/^[\\/]+/, "");
  return left + "/" + right;
}

function __worktreeErrorPayload(error) {
  const message = __hostErrMsg(error);
  const forceRequired = !!(error && (error.forceRequired === true || (error.data && error.data.forceRequired === true)));
  return { kind: "error", message, ...(forceRequired ? { forceRequired: true } : {}) };
}

function __worktreeSnapshot(pid) {
  const boot = __worktreeBootMeta();
  const state = __host.worktreeState;
  const project = __worktreeProject(pid || __worktreePid(boot));
  return {
    selected: state.selected === undefined ? null : state.selected,
    strategies: Array.from(state.strategies.keys()),
    rows: Array.from(project.rows.values()),
    errors: state.errors.slice(),
  };
}

function __rebuildWorktreeStrategies(throwOnError, targetEntries) {
  const transforms = targetEntries || __host.worktreeTransforms;
  const state = { strategies: new Map(), selected: undefined, errors: [] };
  for (const entry of transforms) {
    const snapshotStrategies = new Map(state.strategies);
    const snapshotSelected = state.selected;
    const editor = {
      add(definition) {
        if (!definition || typeof definition !== "object") throw new Error("worktree editor.add expects an object");
        if (typeof definition.id !== "string" || !definition.id) throw new Error("worktree strategy id is required");
        state.strategies.set(definition.id, definition);
        state.selected = definition.id;
      },
    };
    try {
      const result = entry.callback(editor);
      if (__isThenable(result) || __isEffect(result)) throw new Error("worktree.transform callback must be synchronous");
    } catch (error) {
      state.strategies = snapshotStrategies;
      state.selected = snapshotSelected;
      const message = "worktree.transform failed: " + __hostErrMsg(error);
      state.errors.push({ plugin: entry.plugin, message });
      if (throwOnError) throw new Error(message);
      __hostLog("warn", [message]);
    }
  }
  __host.worktreeState = state;
  return state;
}

function __makeWorktreeDomain(pluginIndex) {
  return {
    async transform(callback) {
      return __registerTransform("worktree", pluginIndex, callback);
    },
    async reload() {
      __rebuildWorktreeStrategies(false);
    },
    async create(input) {
      return __worktreePluginCreate(input || {}, undefined);
    },
    async remove(input) {
      return __worktreePluginRemove(input || {}, undefined);
    },
    async list(input) {
      const pid = __worktreePid(__worktreeBootMeta());
      return Array.from(__worktreeProject(pid).rows.values());
    },
    async refresh() {},
  };
}

function __storageHostCall(op, pluginId, key, value) {
  if (typeof globalThis.__opencode_storage !== "function") return null;
  try {
    const raw = globalThis.__opencode_storage(
      String(op),
      String(pluginId || ""),
      String(key === undefined ? "" : key),
      value === undefined ? "" : JSON.stringify(value),
    );
    const parsed = JSON.parse(String(raw));
    if (parsed && typeof parsed === "object" && parsed.error !== undefined) {
      throw new Error(String(parsed.error));
    }
    return parsed;
  } catch (error) {
    if (globalThis.__opencode_storage_available === true) throw error;
    return null;
  }
}

function __makeStorageDomain(pluginId) {
  const fallbackProject = () => __worktreeProject(__worktreePid(__worktreeBootMeta()));
  return {
    async get(key) {
      const host = __storageHostCall("get", pluginId, key);
      if (host) return host.found ? host.value : undefined;
      return fallbackProject().storage.get(String(key));
    },
    async set(key, value) {
      const host = __storageHostCall("set", pluginId, key, value);
      if (host) return;
      fallbackProject().storage.set(String(key), value);
    },
    async remove(key) {
      const host = __storageHostCall("remove", pluginId, key);
      if (host) return;
      fallbackProject().storage.delete(String(key));
    },
    async scan(input) {
      const prefix = input && typeof input.prefix === "string" ? input.prefix : "";
      const after = input && typeof input.after === "string" ? input.after : undefined;
      const limit = input && typeof input.limit === "number" ? input.limit : undefined;
      const host = __storageHostCall("scan", pluginId, JSON.stringify({ prefix, after, limit }));
      if (host) {
        const result = { entries: Array.isArray(host.entries) ? host.entries : [] };
        if (host.next !== undefined && host.next !== null) result.next = host.next;
        return result;
      }
      const project = fallbackProject();
      const entries = [];
      for (const [key, value] of project.storage.entries()) {
        if (key.startsWith(prefix)) entries.push({ key, value });
      }
      return { entries };
    },
  };
}

async function __worktreeInvokeCreate(project, strategy, input) {
  let signal;
  try {
    signal = new AbortController().signal;
  } catch (_) {
    signal = { aborted: false, throwIfAborted() {}, addEventListener() {}, removeEventListener() {} };
  }
  const created = await __settlePluginResult(
    strategy.create(
      {
        directory: input.directory,
        sourceDirectory: input.sourceDirectory,
        branch: input.branch,
      },
      { signal },
    ),
  );
  const resultDirectory = __worktreeCanonical(
    created && typeof created.directory === "string" && created.directory ? created.directory : input.directory,
  );
  project.rows.set(resultDirectory, { directory: resultDirectory, strategy: strategy.id });
  return { directory: resultDirectory, strategy: strategy.id };
}

async function __worktreePluginCreate(input, strategyIdOverride) {
  const boot = __worktreeBootMeta();
  if (!boot) throw new Error("worktree plugin host is not booted");
  const pid = String((input && input.projectID) || boot.projectID || "global");
  const project = __worktreeProject(pid);
  const state = __host.worktreeState;
  const strategyId = strategyIdOverride || state.selected;
  const strategy = strategyId ? state.strategies.get(strategyId) : undefined;
  if (!strategy) throw new Error("no worktree strategy selected");
  const destination =
    input && typeof input.directory === "string" && input.directory
      ? input.directory
      : boot.destination || __worktreeJoin(boot.configDirectory || ".", "worktrees");
  __worktreeMkdirp(destination);
  const sourceDirectory =
    (input && typeof input.from === "string" && input.from) ||
    ((Array.isArray(boot.roots) && boot.roots[0]) || boot.configDirectory || ".");
  const name =
    input && typeof input.name === "string" && input.name
      ? input.name
      : "wt-" + Math.random().toString(36).slice(2, 10);
  let directory = __worktreeJoin(destination, name);
  let suffix = 1;
  while (__worktreeExists(directory)) {
    suffix += 1;
    directory = __worktreeJoin(destination, name + "-" + suffix);
  }
  const created = await __worktreeInvokeCreate(project, strategy, {
    directory,
    sourceDirectory,
    branch: input && input.branch,
  });
  return { directory: created.directory };
}

async function __worktreePluginRemove(input, strategyIdOverride) {
  const boot = __worktreeBootMeta();
  const pid = String((input && input.projectID) || (boot && boot.projectID) || "global");
  const project = __worktreeProject(pid);
  const directory = String((input && input.directory) || "");
  const canonical = __worktreeCanonical(directory);
  const stored = project.rows.get(directory) || project.rows.get(canonical);
  const strategyId = strategyIdOverride || (stored && stored.strategy) || __host.worktreeState.selected;
  const strategy = strategyId ? __host.worktreeState.strategies.get(strategyId) : undefined;
  if (!strategy) throw new Error("no worktree strategy selected");
  let signal;
  try {
    signal = new AbortController().signal;
  } catch (_) {
    signal = { aborted: false, throwIfAborted() {}, addEventListener() {}, removeEventListener() {} };
  }
  await __settlePluginResult(
    strategy.remove({ directory, force: !!(input && input.force) }, { signal }),
  );
  project.rows.delete(directory);
  project.rows.delete(canonical);
}

async function __worktreeRefreshStrategies(payload) {
  const boot = payload.boot || __worktreeBootMeta();
  const pid = __worktreePid(boot);
  const project = __worktreeProject(pid);
  const state = __host.worktreeState;
  const roots = Array.isArray(payload.roots) ? payload.roots : boot && Array.isArray(boot.roots) ? boot.roots : [];
  const entries = [];
  for (const root of roots) {
    if (!__worktreeExists(root)) continue;
    for (const strategy of state.strategies.values()) {
      try {
        let signal;
        try {
          signal = new AbortController().signal;
        } catch (_) {
          signal = { aborted: false, throwIfAborted() {}, addEventListener() {}, removeEventListener() {} };
        }
        const listed = await __settlePluginResult(strategy.list(root, { signal }));
        for (const entry of listed || []) {
          if (!entry || typeof entry.directory !== "string") continue;
          const directory = __worktreeCanonical(entry.directory);
          const strat = entry.type === "worktree" ? strategy.id : undefined;
          entries.push({ directory, ...(strat ? { strategy: strat } : {}) });
          project.rows.set(directory, { directory, ...(strat ? { strategy: strat } : {}) });
        }
      } catch (error) {
        __hostLog("warn", ["worktree strategy " + strategy.id + " list failed: " + __hostErrMsg(error)]);
      }
    }
  }
  return { ...__worktreeSnapshot(pid), entries };
}

function __makeExperimentalDomain(pluginIndex, base) {
  const result = Object.assign({}, base && typeof base === "object" ? base : {});
  result.artifact = __makeArtifactDomain(pluginIndex);
  result.generate = __unsupportedFamily("experimental.generate");
  result.terminal = __unsupportedFamily("experimental.terminal");
  result.automation = __unsupportedFamily("experimental.automation");
  result.push = __unsupportedFamily("experimental.push");
  return result;
}

const __baseMakeCtx = globalThis.__opencode_make_ctx;
globalThis.__opencode_make_ctx = (options, locationDirectory, version, pluginId) => {
  const base = __baseMakeCtx(options, locationDirectory, version);
  if (!base.options || typeof base.options !== "object" || Array.isArray(base.options)) base.options = {};
  const pluginIndex = __hostCurrentPlugin();
  base.tool = __hybridDomain(__makeToolDomain(pluginIndex));
  base.command = __hybridDomain(__makeCommandDomain(pluginIndex));
  base.permission = __hybridDomain(__makePermissionDomain(pluginIndex));
  base.session = __hybridDomain(__makeSessionDomain(pluginIndex, locationDirectory));
  base.event = __makeEventDomain(pluginIndex, pluginId || "");
  base.storage = __hybridDomain(__makeStorageDomain(pluginId || ""));
  base.worktree = __hybridDomain(__makeWorktreeDomain(pluginIndex));
  const boot = __worktreeBootMeta();
  if (boot && boot.location && typeof boot.location === "object") {
    if (boot.location.project) base.location.project = boot.location.project;
    if (boot.location.directory && (!base.location.directory || base.location.directory === ".")) {
      base.location.directory = boot.location.directory;
    }
  }
  const experimental = __makeExperimentalDomain(pluginIndex, base.experimental);
  experimental.artifact = __hybridDomain(experimental.artifact);
  base.experimental = experimental;
  if (base.rpc && typeof base.rpc.register === "function" && base.rpc.register.__opencode_hybrid !== true) {
    const register = __hybridMethod(base.rpc.register);
    base.rpc.register = register;
  }
  base.plugin = base.plugin || { list: async () => ({ location: { directory: locationDirectory }, data: [] }) };
  return base;
};

const __baseRollbackPlugin = globalThis.__opencode_rollback_plugin;
globalThis.__opencode_rollback_plugin = (index) => {
  const wanted = Number(index);
  if (typeof __baseRollbackPlugin === "function") __baseRollbackPlugin(index);
  __host.toolTransforms = __host.toolTransforms.filter((entry) => entry.plugin !== wanted);
  __host.commandTransforms = __host.commandTransforms.filter((entry) => entry.plugin !== wanted);
  __host.hooks = __host.hooks.filter((entry) => entry.plugin !== wanted);
  __syncHostHooks();
  __host.artifactTransforms = __host.artifactTransforms.filter((entry) => entry.plugin !== wanted);
  __host.worktreeTransforms = __host.worktreeTransforms.filter((entry) => entry.plugin !== wanted);
  for (const entry of Array.from(__host.busStreams)) {
    if (entry.owner === wanted) entry.finish();
  }
  __rebuildTools(false);
  __rebuildCommands(false);
  __rebuildArtifacts(false);
  __rebuildWorktreeStrategies(false);
};

// ===========================================================================
// Hook trigger
// ===========================================================================

async function __triggerHook(domain, name, event) {
  const hooks = __host.hooks.filter((entry) => entry.domain === domain && entry.name === name);
  for (const entry of hooks) {
    if (entry.options && entry.options.providerID !== undefined) {
      const model = event && event.model;
      if (!model || model.providerID !== entry.options.providerID) continue;
    }
    await __settlePluginResult(entry.callback(event));
  }
  return event;
}

// ===========================================================================
// Artifact base64 helpers + provider calls
// ===========================================================================

const __b64chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const __b64lookup = (() => {
  const table = {};
  for (let i = 0; i < __b64chars.length; i++) table[__b64chars[i]] = i;
  return table;
})();

function __decodeBase64(text) {
  const clean = String(text || "").replace(/[^A-Za-z0-9+/=]/g, "");
  const out = [];
  let buffer = 0;
  let bits = 0;
  for (const ch of clean) {
    if (ch === "=") break;
    const value = __b64lookup[ch];
    if (value === undefined) continue;
    buffer = (buffer << 6) | value;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      out.push((buffer >> bits) & 0xff);
    }
  }
  return new Uint8Array(out);
}

function __encodeBase64(bytes) {
  const data = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes.buffer || bytes);
  let out = "";
  for (let i = 0; i < data.length; i += 3) {
    const b0 = data[i];
    const b1 = i + 1 < data.length ? data[i + 1] : 0;
    const b2 = i + 2 < data.length ? data[i + 2] : 0;
    const triple = (b0 << 16) | (b1 << 8) | b2;
    out += __b64chars[(triple >> 18) & 63];
    out += __b64chars[(triple >> 12) & 63];
    out += i + 1 < data.length ? __b64chars[(triple >> 6) & 63] : "=";
    out += i + 2 < data.length ? __b64chars[triple & 63] : "=";
  }
  return out;
}

function __decodeAssetMap(input) {
  const out = {};
  if (!input || typeof input !== "object") return out;
  for (const key of Object.keys(input)) {
    const file = input[key];
    if (!file || typeof file !== "object") continue;
    out[key] = {
      bytes: __decodeBase64(file.bytesBase64 || file.bytes || ""),
      contentType: String(file.contentType || "application/octet-stream"),
    };
  }
  return out;
}

function __decodeFileBytesMap(input) {
  const out = {};
  if (!input || typeof input !== "object") return out;
  for (const key of Object.keys(input)) {
    out[key] = __decodeBase64(input[key]);
  }
  return out;
}

function __encodeFileBytesMap(map) {
  const out = {};
  if (!map || typeof map !== "object") return out;
  for (const key of Object.keys(map)) {
    const value = map[key];
    const bytes = value instanceof Uint8Array ? value : new Uint8Array(value && value.buffer ? value.buffer : value || []);
    out[key] = __encodeBase64(bytes);
  }
  return out;
}

function __artifactProviderMetadata(def) {
  const meta = {
    id: def.id,
    name: def.name === undefined ? def.id : String(def.name),
    capabilities: Array.isArray(def.capabilities) ? def.capabilities.map(String) : [],
    audiences: Array.isArray(def.audiences) ? def.audiences.map(String) : [],
    defaultAudience: def.defaultAudience === undefined ? "local" : String(def.defaultAudience),
    prompt: def.prompt === undefined ? "" : String(def.prompt),
  };
  return meta;
}

async function __callArtifactProvider(providerId, op, payload) {
  __rebuildArtifacts(false);
  const def = __host.artifactState.providers.get(String(providerId));
  if (!def) return { __not_found: true };
  const signal = __newEnv().signal;
  if (op === "destination") {
    const value = await __settlePluginResult(def.destination({ id: payload.id, title: payload.title, receipt: payload.receipt }, { signal }));
    return { value };
  }
  if (op === "create" || op === "update") {
    const input = Object.assign({}, payload.input || payload || {});
    delete input.provider;
    delete input.op;
    delete input.payload;
    if (input.id === undefined && payload.id !== undefined) input.id = payload.id;
    input.assets = __decodeAssetMap(input.assets);
    input.serverFiles = __decodeFileBytesMap(input.serverFiles);
    const inv = { signal };
    const result = op === "create"
      ? await __settlePluginResult(def.create(input, inv))
      : await __settlePluginResult(def.update(input.id !== undefined ? input.id : payload.id, input, inv));
    return { result: result || {} };
  }
  if (op === "read") {
    const result = await __settlePluginResult(def.read(payload.id, payload.receipt, { signal }));
    return { files: __encodeFileBytesMap(result) };
  }
  if (op === "delete") {
    await __settlePluginResult(def.delete(payload.id, payload.receipt, { signal }));
    return {};
  }
  throw new Error("unsupported artifact provider op: " + op);
}

// ===========================================================================
// Host dispatch used by Rust plugin_host::handle_host_request
// ===========================================================================

globalThis.__opencode_host_dispatch = async (op, payloadText) => {
  try {
    const payload = JSON.parse(payloadText || "{}");
    let result;
    switch (op) {
      case "tools": {
        __rebuildTools(false);
        result = {
          tools: Array.from(__host.toolState.tools.values()).map(__toolMetadata),
          namespaces: Array.from(__host.toolState.namespaces.values()),
          errors: __host.toolState.errors,
        };
        break;
      }
      case "call_tool": {
        result = await __callPluginTool(payload.id, payload.input, payload.context || {});
        break;
      }
      case "trigger_hook": {
        result = await __triggerHook(payload.domain, payload.name, payload.event || {});
        break;
      }
      case "commands": {
        __rebuildCommands(false);
        result = {
          commands: Array.from(__host.commandState.values()).map((item) => {
            const info = { name: item.name };
            if (item.description !== undefined) info.description = item.description;
            return info;
          }),
        };
        break;
      }
      case "run_command": {
        __rebuildCommands(false);
        const def = __host.commandState.get(String(payload.name));
        if (!def) {
          result = { kind: "not_found" };
          break;
        }
        const actionsStart = __host.actions.length;
        try {
          await __settlePluginResult(def.execute(payload.invocation || {}));
          result = { kind: "ok", actions: __host.actions.slice(actionsStart) };
          __host.actions.length = actionsStart;
        } catch (error) {
          __host.actions.length = actionsStart;
          result = { kind: "error", message: __hostErrMsg(error) };
        }
        break;
      }
      case "artifact_providers": {
        __rebuildArtifacts(false);
        result = {
          providers: Array.from(__host.artifactState.providers.values()).map(__artifactProviderMetadata),
          default: __host.artifactState.defaultId === undefined ? null : __host.artifactState.defaultId,
        };
        break;
      }
      case "artifact_call": {
        result = await __callArtifactProvider(payload.provider, payload.op, payload);
        break;
      }
      case "artifact_transform": {
        const operations = Array.isArray(payload.operations) ? payload.operations : [];
        for (const op of operations) {
          if (!op || typeof op !== "object" || typeof op.op !== "string") {
            throw new Error("artifact_transform expects operations with op");
          }
          if (op.op === "remove") {
            if (typeof op.id !== "string" || !op.id) throw new Error("artifact_transform remove requires id");
          } else if (op.op === "default") {
            if (op.id !== null && op.id !== undefined && typeof op.id !== "string") {
              throw new Error("artifact_transform default requires string or null id");
            }
          } else {
            throw new Error("unsupported artifact_transform op: " + op.op);
          }
        }
        const entry = {
          id: __host.nextRegistrationId++,
          plugin: -1,
          callback(editor) {
            for (const op of operations) {
              if (op.op === "remove") editor.remove(String(op.id));
              else if (op.op === "default") editor.default.set(op.id === null || op.id === undefined ? undefined : String(op.id));
            }
          },
        };
        __host.artifactTransforms.push(entry);
        try {
          __rebuildArtifacts(true);
        } catch (error) {
          __host.artifactTransforms = __host.artifactTransforms.filter((item) => item !== entry);
          __rebuildArtifacts(false);
          throw error;
        }
        result = {
          providers: Array.from(__host.artifactState.providers.values()).map(__artifactProviderMetadata),
          default: __host.artifactState.defaultId === undefined ? null : __host.artifactState.defaultId,
        };
        break;
      }
      case "worktree_boot": {
        __worktreeSetBoot(payload);
        const pid = __worktreePid(payload);
        result = __worktreeSnapshot(pid);
        break;
      }
      case "worktree_create": {
        if (payload && payload.boot) __worktreeSetBoot(payload.boot);
        const boot = payload && payload.boot ? payload.boot : __worktreeBootMeta();
        const pid = String((payload && payload.projectID) || __worktreePid(boot));
        const project = __worktreeProject(pid);
        const state = __host.worktreeState;
        const strategyId = (payload && payload.strategyID) || state.selected;
        const strategy = strategyId ? state.strategies.get(strategyId) : undefined;
        if (!strategy) {
          result = { kind: "error", message: "no worktree strategy selected" };
          break;
        }
        try {
          const input = (payload && payload.input) || {};
          const created = await __worktreeInvokeCreate(project, strategy, {
            directory: String(input.directory || ""),
            sourceDirectory: String(input.sourceDirectory || ""),
            branch: input.branch,
          });
          result = {
            kind: "ok",
            directory: created.directory,
            strategy: created.strategy,
            rows: Array.from(project.rows.values()),
          };
        } catch (error) {
          result = __worktreeErrorPayload(error);
        }
        break;
      }
      case "worktree_remove": {
        if (payload && payload.boot) __worktreeSetBoot(payload.boot);
        const boot = payload && payload.boot ? payload.boot : __worktreeBootMeta();
        const pid = String((payload && payload.projectID) || __worktreePid(boot));
        const project = __worktreeProject(pid);
        try {
          const input = Object.assign({}, (payload && payload.input) || {}, { projectID: pid });
          await __worktreePluginRemove(input, payload && payload.strategyID);
          result = { kind: "ok", rows: Array.from(project.rows.values()) };
        } catch (error) {
          result = __worktreeErrorPayload(error);
        }
        break;
      }
      case "worktree_refresh": {
        if (payload && payload.boot) __worktreeSetBoot(payload.boot);
        result = await __worktreeRefreshStrategies(payload || {});
        break;
      }
      default:
        throw new Error("unknown plugin host op: " + String(op));
    }
    return JSON.stringify({ ok: result === undefined ? null : result });
  } catch (error) {
    const out = { err: __hostErrMsg(error) };
    if (error && error.metadata !== undefined) out.metadata = error.metadata;
    return JSON.stringify(out);
  }
};
