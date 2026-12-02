package store

import (
	"context"
	"errors"

	"github.com/gofrs/uuid/v5"

	"github.com/reynn/notifier/internal/types"
)

var ErrNotFound = errors.New("notification not found")

type (
	Writer interface {
		SaveNotification(ctx context.Context, id uuid.UUID, n *types.Notification) error
	}
	Reader interface {
		NotificationByID(ctx context.Context, id uuid.UUID) (*types.Notification, error)
	}
	ReaderWriter interface {
		Reader
		Writer
	}
)
