package store

import (
	"context"
	"errors"
	"fmt"

	"github.com/gofrs/uuid/v5"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
	_ "github.com/lib/pq"

	"github.com/reynn/notifier/internal/types"
)

type (
	postgresNotification struct{}
	Config               struct {
		Host     string
		Port     int
		User     string
		Password string
		DBName   string
	}
	Postgres struct {
		db *pgxpool.Pool
	}
)

func NewPostgres(ctx context.Context, cfg Config) (*Postgres, error) {
	dbInfo := fmt.Sprintf("host=%s port=%d user=%s password=%s dbname=%s sslmode=disable",
		cfg.Host, cfg.Port, cfg.User, cfg.Password, cfg.DBName)
	pgxCfg, err := pgxpool.ParseConfig(dbInfo)
	if err != nil {
		return nil, fmt.Errorf("new postgres store: unable to parse postgres config: %w", err)
	}

	pool, err := pgxpool.NewWithConfig(ctx, pgxCfg)
	if err != nil {
		return nil, fmt.Errorf("new postgres store: unable to create pool: %w", err)
	}
	return &Postgres{
		db: pool,
	}, nil
}

func (s *Postgres) SaveNotification(ctx context.Context, n *types.Notification) error {
	resp, err := s.db.Exec(ctx, postgresWrite, n)
	if err != nil {
		return fmt.Errorf("failed to write notification: %w", err)
	}
	if resp.RowsAffected() == 0 {
		return fmt.Errorf("failed to write notification: no rows affected")
	}
	return nil
}

func (s *Postgres) NotificationByID(ctx context.Context, id uuid.UUID) (*types.Notification, error) {
	rows, err := s.db.Query(ctx, postgresRetrieveByIDSQL, id.String())
	if err != nil {
		return nil, fmt.Errorf("notification by id: query failed: %w", err)
	}

	out, err := pgx.CollectExactlyOneRow(rows, pgx.RowToAddrOfStructByNameLax[types.Notification])
	if err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return nil, ErrNotFound
		}
		return nil, fmt.Errorf("notification by id: collect error: %w", err)
	}

	return out, nil
}
