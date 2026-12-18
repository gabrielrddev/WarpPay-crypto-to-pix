package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"sync"
	"syscall"
	"time"
)

const (
	orderHeader      = "X-WarpPay-Order"
	orderRunning     = "running"
	orderCompleted   = "completed"
	orderStopped     = "stopped"
	orderNeedsReview = "needs_review"
	maxOrderBytes    = 4 * maxEventLineBytes
)

var (
	orderTokenPattern = regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$`)
	errOrderExists    = errors.New("order already exists")
)

type order struct {
	ID               string           `json:"id"`
	Flow             string           `json:"flow"`
	State            string           `json:"state"`
	Events           []map[string]any `json:"events"`
	CreatedAt        int64            `json:"created_at"`
	UpdatedAt        int64            `json:"updated_at"`
	Stage            string           `json:"stage"`
	ToAddress        string           `json:"to_address,omitempty"`
	QuotedUnits      uint64           `json:"quoted_units,omitempty"`
	DepositUnits     uint64           `json:"deposit_units,omitempty"`
	DepositFromBlock uint64           `json:"deposit_from_block,omitempty"`
	DepositExpiresAt int64            `json:"deposit_expires_at,omitempty"`
	Network          int64            `json:"network"`
	Profile          string           `json:"profile,omitempty"`
	PixKeyType       string           `json:"pix_key_type,omitempty"`
	SealedPixKey     string           `json:"sealed_pix_key,omitempty"`
	SealedTransfer   string           `json:"sealed_transfer,omitempty"`
	Receipt          map[string]any   `json:"receipt"`
}

type orderStore struct {
	dir    string
	mu     sync.Mutex
	active map[string]struct{}
}

func openOrderStore(dir string) (*orderStore, *os.File, error) {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return nil, nil, fmt.Errorf("create state directory: %w", err)
	}
	info, err := os.Stat(dir)
	if err != nil {
		return nil, nil, fmt.Errorf("inspect state directory: %w", err)
	}
	if info.Mode().Perm()&0o077 != 0 {
		return nil, nil, errors.New("state directory must be private (chmod 700)")
	}
	lock, err := os.OpenFile(filepath.Join(dir, "lock"), os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, nil, fmt.Errorf("open state lock: %w", err)
	}
	if err := syscall.Flock(int(lock.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		return nil, nil, errors.Join(fmt.Errorf("lock state directory: %w", err), lock.Close())
	}
	return &orderStore{dir: dir, active: make(map[string]struct{})}, lock, nil
}

func orderKey(token string) string {
	digest := sha256.Sum256([]byte(token))
	return hex.EncodeToString(digest[:])
}

func (s *orderStore) begin(key string, entry *order) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := os.Stat(s.path(key))
	switch {
	case err == nil:
		return errOrderExists
	case !errors.Is(err, os.ErrNotExist):
		return fmt.Errorf("check order: %w", err)
	}
	if err := s.save(key, entry); err != nil {
		return err
	}
	s.active[key] = struct{}{}
	return nil
}

func (s *orderStore) release(key string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.active, key)
}

func (s *orderStore) claimRecovery(key string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, active := s.active[key]; active {
		return false
	}
	s.active[key] = struct{}{}
	return true
}

func (s *orderStore) load(key string) (order, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	file, err := os.Open(s.path(key))
	if err != nil {
		return order{}, false, err
	}
	decoder := json.NewDecoder(io.LimitReader(file, maxOrderBytes))
	decoder.UseNumber()
	var entry order
	err = errors.Join(decoder.Decode(&entry), file.Close())
	_, active := s.active[key]
	return entry, active, err
}

func (s *orderStore) path(key string) string {
	return filepath.Join(s.dir, key+".json")
}

func (s *orderStore) save(key string, entry *order) error {
	entry.UpdatedAt = nowMillis()
	payload, err := json.Marshal(entry)
	if err != nil {
		return fmt.Errorf("encode order: %w", err)
	}
	if len(payload) >= maxOrderBytes {
		return errors.New("order record exceeds its size limit")
	}
	return replaceOrderFile(s.path(key), payload)
}

func nowMillis() int64 {
	return time.Now().UnixMilli()
}

func replaceOrderFile(path string, payload []byte) (err error) {
	dir := filepath.Dir(path)
	temp, err := os.CreateTemp(dir, ".order-*")
	if err != nil {
		return fmt.Errorf("create order file: %w", err)
	}
	defer func() {
		if err != nil {
			removeErr := os.Remove(temp.Name())
			if !errors.Is(removeErr, os.ErrNotExist) {
				err = errors.Join(err, removeErr)
			}
		}
	}()
	_, writeErr := temp.Write(payload)
	err = errors.Join(writeErr, temp.Sync(), temp.Close())
	if err != nil {
		return fmt.Errorf("write order file: %w", err)
	}
	if err := os.Rename(temp.Name(), path); err != nil {
		return fmt.Errorf("replace order file: %w", err)
	}
	return syncDirectory(dir)
}

func syncDirectory(path string) error {
	dir, err := os.Open(path)
	if err != nil {
		return fmt.Errorf("open state directory: %w", err)
	}
	return errors.Join(dir.Sync(), dir.Close())
}

func (a *app) handleOrder(w http.ResponseWriter, r *http.Request) {
	key, valid := readOrderKey(r)
	if !valid {
		http.Error(w, "invalid order token", http.StatusBadRequest)
		return
	}
	entry, active, err := a.orders.load(key)
	if err != nil {
		writeOrderError(w, err)
		return
	}
	if entry.State == orderRunning && !active {
		entry.State = orderNeedsReview
	}
	writeOrder(w, entry)
}

func readOrderKey(r *http.Request) (string, bool) {
	token := r.Header.Get(orderHeader)
	if !orderTokenPattern.MatchString(token) {
		return "", false
	}
	return orderKey(token), true
}

func writeOrderError(w http.ResponseWriter, err error) {
	if errors.Is(err, os.ErrNotExist) {
		http.Error(w, "order not found", http.StatusNotFound)
		return
	}
	slog.Error("failed to read order", "error", err)
	http.Error(w, "order unavailable", http.StatusInternalServerError)
}

func writeOrder(w http.ResponseWriter, entry order) {
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	snapshot := struct {
		ID     string           `json:"id"`
		Flow   string           `json:"flow"`
		State  string           `json:"state"`
		Events []map[string]any `json:"events"`
	}{ID: entry.ID, Flow: entry.Flow, State: entry.State, Events: entry.Events}
	if err := json.NewEncoder(w).Encode(snapshot); err != nil {
		slog.Error("failed to write order response", "request_id", entry.ID, "error", err)
	}
}
