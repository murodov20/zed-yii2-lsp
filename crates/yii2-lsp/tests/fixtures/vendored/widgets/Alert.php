<?php

namespace app\widgets;

use yii\base\Widget;

class Alert extends Widget
{
    /** @var string One of info, warning, danger */
    public $type = 'info';
}
