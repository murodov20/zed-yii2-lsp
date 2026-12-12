<?php

namespace yii\base;

/**
 * @property-read string|bool $viewFile The view file currently being rendered.
 */
class View extends Component
{
    /** @var ViewContextInterface the context under which renderFile() is being called. */
    public $context;

    public function render($view, $params = [], $context = null)
    {
    }

    public function renderFile($viewFile, $params = [], $context = null)
    {
    }

    protected function findViewFile($view, $context = null)
    {
    }
}
