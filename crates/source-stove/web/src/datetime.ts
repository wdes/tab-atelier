// SPDX-License-Identifier: MPL-2.0

import { ref } from 'vue'

/// Central date/time formatting service. All UI dates go through one stored
/// user timezone instead of the browser's local timezone.
export class DateTimeFormatter {
  private readonly timeZoneRef = ref('UTC')

  getTimeZone(): string {
    return this.timeZoneRef.value
  }

  setTimeZone(value: string): void {
    const trimmed = value.trim()
    this.timeZoneRef.value = trimmed === '' ? 'UTC' : trimmed
  }

  formatDate(value: string | number | null | undefined): string {
    const date = this.toDate(value)
    if (!date) {
      return 'date unavailable'
    }
    const formatter = this.formatter({
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
    })
    return formatter ? formatter.format(date) : date.toISOString().slice(0, 10)
  }

  formatDateTime(value: string | number | null | undefined): string {
    const date = this.toDate(value)
    if (!date) {
      return 'never'
    }
    const formatter = this.formatter({
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
      hour12: false,
    })
    return formatter ? formatter.format(date) : date.toISOString()
  }

  private formatter(options: Intl.DateTimeFormatOptions): Intl.DateTimeFormat | null {
    try {
      return new Intl.DateTimeFormat('en-GB', {
        ...options,
        timeZone: this.timeZoneRef.value,
      })
    } catch {
      try {
        return new Intl.DateTimeFormat('en-GB', { ...options, timeZone: 'UTC' })
      } catch {
        return null
      }
    }
  }

  private toDate(value: string | number | null | undefined): Date | null {
    if (value === null || value === undefined || value === '') {
      return null
    }
    const date = typeof value === 'number' ? new Date(value * 1000) : new Date(value)
    return Number.isNaN(date.getTime()) ? null : date
  }
}

export const dateTime = new DateTimeFormatter()

export function setTimeZone(timeZone: string): void {
  dateTime.setTimeZone(timeZone)
}

export function getTimeZone(): string {
  return dateTime.getTimeZone()
}

export function formatDate(value: string | number | null | undefined): string {
  return dateTime.formatDate(value)
}

export function formatDateTime(value: string | number | null | undefined): string {
  return dateTime.formatDateTime(value)
}
