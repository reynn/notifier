package main

import (
	"context"
	"fmt"
	"log/slog"
	"os"
	"os/signal"

	"golang.org/x/sync/errgroup"

	"github.com/reynn/notifier/internal/api"
	"github.com/reynn/notifier/internal/api/notifier"
	"github.com/reynn/notifier/internal/config"
	"github.com/reynn/notifier/internal/constants"
	"github.com/reynn/notifier/internal/notification"
	"github.com/reynn/notifier/internal/notifiers"
	"github.com/reynn/notifier/internal/store"
	"github.com/reynn/notifier/internal/types"
)

func main() {
	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, os.Kill)
	defer cancel()

	logger := slog.New(slog.NewJSONHandler(os.Stdout, &slog.HandlerOptions{
		// AddSource: true,
		Level: slog.LevelDebug.Level(),
		ReplaceAttr: func(groups []string, a slog.Attr) slog.Attr {
			return a
		},
	})).With(
		slog.String("app-version", constants.AppVersion),
		slog.String("app-name", constants.AppName),
		slog.String("app-module", constants.AppModule),
	)

	cfg := config.Load()

	if err := run(ctx, logger, cfg); err != nil {
		slog.Error("application error", slog.String("error", err.Error()))
	}
}

func run(ctx context.Context, logger *slog.Logger, cfg *config.Settings) error {
	psqlStore, storeErr := store.NewPostgres(ctx, store.Config{
		Host:     cfg.Postgres.Host,
		Port:     cfg.Postgres.Port,
		User:     cfg.Postgres.User,
		Password: cfg.Postgres.Pass,
		DBName:   cfg.Postgres.Database,
	})
	if storeErr != nil {
		return fmt.Errorf("unable to create postgres store: %w", storeErr)
	}

	apiServer := api.New(&api.Config{
		Port:   cfg.HTTP.Port,
		Logger: logger,
		Notifier: notifier.NewService(notifier.Config{
			Store: psqlStore,
			Notifiers: map[types.NotificationType]notifiers.Sender{
				types.NotificationTypeEmail: notifiers.NewEmailNotifier(),
			},
		}),
	})

	wg, gCtx := errgroup.WithContext(ctx)

	wg.Go(func() error {
		return apiServer.Start(gCtx)
	})

	wg.Go(func() error {
		s, e := notification.NewService()
		if e != nil {
			return fmt.Errorf("creating notification service, %w", e)
		}
		return s.Start(gCtx)
	})

	return wg.Wait()
}
