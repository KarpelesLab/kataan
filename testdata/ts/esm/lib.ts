export type Greeting = `hello ${string}`;
export const VERSION: string = "1.0";
export function greet(name: string): Greeting {
  return `hello ${name}`;
}
export default (42 as number);
