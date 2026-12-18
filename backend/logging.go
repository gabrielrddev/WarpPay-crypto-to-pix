package main

import (
	"context"
	"log/slog"
	"runtime/debug"
)

type stackHandler struct{ slog.Handler }

func (handler stackHandler) Handle(ctx context.Context, record slog.Record) error {
	if record.Level >= slog.LevelError {
		record.AddAttrs(slog.String("stack", string(debug.Stack())))
	}
	return handler.Handler.Handle(ctx, record)
}

func (handler stackHandler) WithAttrs(attrs []slog.Attr) slog.Handler {
	return stackHandler{handler.Handler.WithAttrs(attrs)}
}

func (handler stackHandler) WithGroup(name string) slog.Handler {
	return stackHandler{handler.Handler.WithGroup(name)}
}
