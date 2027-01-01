import { type ClassValue, clsx } from "clsx";
import { twMerge } from "tailwind-merge";

/** Joins class names and resolves conflicting Tailwind utility classes. */
export function cn(...inputs: ClassValue[]): string {
	return twMerge(clsx(inputs));
}
