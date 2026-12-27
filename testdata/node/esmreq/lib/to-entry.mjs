import { entry } from "../cycle.mjs";
console.log("to-entry body (never runs)");
export const back = () => entry;
