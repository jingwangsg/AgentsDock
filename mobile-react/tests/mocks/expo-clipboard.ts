export const clipboardWrites: string[] = []
export let clipboardImageResult: { data: string; size: { width: number; height: number } } | null = null
export function setClipboardImageResult(next: { data: string; size: { width: number; height: number } } | null): void {
  clipboardImageResult = next
}
export async function setStringAsync(value: string): Promise<boolean> { clipboardWrites.push(value); return true }
export async function getImageAsync(): Promise<{ data: string; size: { width: number; height: number } } | null> { return clipboardImageResult }
