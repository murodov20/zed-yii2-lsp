<?php

namespace app\components;

use Yii;
use yii\web\Controller;

/**
 * A base controller whose children render from `views/<id>/redesign` when the
 * redesign flag is on, from `views/<id>` otherwise, and from a theme folder
 * when one is set.
 */
abstract class RedesignController extends Controller
{
    public $theme;

    public function getViewPath()
    {
        if ($this->theme !== null) {
            return Yii::getAlias('@app/views/themes/' . self::THEME . '/' . $this->id);
        }
        return Yii::$app->params['redesign'] ? parent::getViewPath() . '/redesign' : parent::getViewPath();
    }

    const THEME = 'dark';
}
