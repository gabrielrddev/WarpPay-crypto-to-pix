package main

import (
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strconv"
)

var errNoFreeDepositAmount = errors.New("no unused deposit amount near the quote")

type depositReservations struct {
	dir    string
	tagMax uint64
}

func (d depositReservations) reserve(quotedUnits uint64, orderID string) (uint64, error) {
	for tag := uint64(1); tag <= d.tagMax; tag++ {
		if quotedUnits > math.MaxUint64-tag {
			break
		}
		amount := quotedUnits + tag
		path := filepath.Join(d.dir, strconv.FormatUint(amount, 10)+".deposit")
		file, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
		if errors.Is(err, os.ErrExist) {
			continue
		}
		if err != nil {
			return 0, fmt.Errorf("reserve deposit amount: %w", err)
		}
		// A late transfer can never settle a later order, including after a restart.
		_, writeErr := file.WriteString(orderID)
		if err := errors.Join(writeErr, file.Sync(), file.Close(), syncDirectory(d.dir)); err != nil {
			return 0, fmt.Errorf("save deposit reservation: %w", err)
		}
		return amount, nil
	}
	return 0, errNoFreeDepositAmount
}
