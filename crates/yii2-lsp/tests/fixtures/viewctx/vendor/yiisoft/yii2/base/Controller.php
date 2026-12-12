<?php

namespace yii\base;

class Controller extends Component implements ViewContextInterface
{
    /** @var string the ID of this controller. */
    public $id;

    /** @var null|string|false the layout */
    public $layout;

    public function render($view, $params = [])
    {
    }

    public function renderPartial($view, $params = [])
    {
    }

    public function getViewPath()
    {
    }
}
