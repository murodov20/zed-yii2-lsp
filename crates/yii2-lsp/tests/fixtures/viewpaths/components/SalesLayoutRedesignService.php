<?php

namespace app\components;

class SalesLayoutRedesignService
{
    public static function getInstance(): self
    {
        return new self();
    }

    public function useRedesignedLayout($action): bool
    {
        return true;
    }
}
