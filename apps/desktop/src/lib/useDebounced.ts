import { useEffect, useState } from "react";

/** `value`, updated only after it has stayed the same for `ms`. */
export function useDebounced<T>(value: T, ms: number): T {
  const [settled, setSettled] = useState(value);
  useEffect(() => {
    const timer = setTimeout(() => {
      setSettled(value);
    }, ms);
    return () => {
      clearTimeout(timer);
    };
  }, [value, ms]);
  return settled;
}

/** Local midnight today, refreshed each minute so the app follows the date. */
export function useToday(): number {
  const [today, setToday] = useState(() => startOfToday());
  useEffect(() => {
    const timer = setInterval(() => {
      setToday(startOfToday());
    }, 60_000);
    return () => {
      clearInterval(timer);
    };
  }, []);
  return today;
}

function startOfToday(): number {
  const date = new Date();
  date.setHours(0, 0, 0, 0);
  return date.getTime();
}
