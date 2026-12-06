export interface Shape { area(): number }
export const square = (side: number): Shape => ({ area: () => side * side });
