package main

import (
	"errors"
	"math"
	"sync"
	"time"
)

var errNoFreeDepositAmount = errors.New("no free deposit amount near the quote")

// depositReservations holds the exact USDT amount (in token units) every open sell order
// is waiting for. Each order gets the quote plus the smallest tag (1..tagMax units) that no
// other open order is using, so one deposit can never settle two orders.
//
// A released amount stays reserved for a cooldown, so a late deposit for an order that
// just timed out cannot settle a new order asking for the same amount.
// ponytail: in memory, so a restart forgets open orders; persist them, or give each order
// its own deposit address, before this handles real customers.
type depositReservations struct {
	mu       sync.Mutex
	reserved map[uint64]bool
	tagMax   uint64
	cooldown time.Duration
}

func newDepositReservations(tagMax uint64, cooldown time.Duration) *depositReservations {
	return &depositReservations{reserved: map[uint64]bool{}, tagMax: tagMax, cooldown: cooldown}
}

func (d *depositReservations) reserve(quotedUnits uint64) (uint64, error) {
	d.mu.Lock()
	defer d.mu.Unlock()
	for tag := uint64(1); tag <= d.tagMax; tag++ {
		if quotedUnits > math.MaxUint64-tag {
			break
		}
		amount := quotedUnits + tag
		if !d.reserved[amount] {
			d.reserved[amount] = true
			return amount, nil
		}
	}
	return 0, errNoFreeDepositAmount
}

func (d *depositReservations) release(amount uint64) {
	time.AfterFunc(d.cooldown, func() {
		d.mu.Lock()
		defer d.mu.Unlock()
		delete(d.reserved, amount)
	})
}
