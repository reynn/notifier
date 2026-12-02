package notification

import "context"

type (
	Service struct{}
)

func NewService() (*Service, error) {
	return nil, nil
}

func (s *Service) Start(ctx context.Context) error {
	return nil
}

func (s *Service) handleMessage()
